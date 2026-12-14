use crate::ai::extract_screen_text;
use crate::ui::ai_session::{ApprovalTarget, PendingAgentAction, WorkspaceAgentSession};
use crate::ui::app_view::WmuxApp;
use crate::ui::block_state::format_memory_bytes;
use crate::ui::theme::Theme;
use crate::ui::win32_window;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use wmux_protocol::ipc::DaemonStateSnapshot;
use wmux_protocol::model::{
    AgentStatus, PaneId, PaneInfo, ProcessTelemetry, TabId, TerminalScreen, WorkspaceId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissionControlEntry {
    pub top_tab_id: Option<TabId>,
    pub top_tab_title: String,
    pub workspace_id: WorkspaceId,
    pub workspace_name: String,
    pub pane_id: PaneId,
    pub pane_title: String,
    pub shell_name: String,
    pub status: AgentStatus,
    pub status_message: Option<String>,
    pub unread: bool,
    pub pending_ai_approval: bool,
    pub elapsed_secs: u64,
    pub tail_lines: Vec<String>,
    pub active_command: Option<String>,
    pub process: Option<ProcessTelemetry>,
}

impl MissionControlEntry {
    pub fn needs_attention(&self) -> bool {
        self.pending_ai_approval
            || matches!(self.status, AgentStatus::WaitingInput | AgentStatus::Error)
            || self.unread
    }

    pub fn priority_rank(&self) -> u8 {
        if self.pending_ai_approval || self.status == AgentStatus::WaitingInput {
            0
        } else if self.status == AgentStatus::Error {
            1
        } else if self.unread {
            2
        } else if self.status == AgentStatus::Running {
            3
        } else {
            4
        }
    }

    pub fn status_badge(&self) -> (&'static str, gpui::Hsla) {
        if self.pending_ai_approval {
            ("待审批", Theme::status_waiting())
        } else {
            match self.status {
                AgentStatus::WaitingInput => ("待输入", Theme::status_waiting()),
                AgentStatus::Error => ("异常", Theme::status_error()),
                AgentStatus::Completed if self.unread => ("完成(未读)", Theme::status_completed()),
                AgentStatus::Completed => ("已完成", Theme::status_completed()),
                AgentStatus::Running => ("运行中", Theme::status_running()),
                AgentStatus::Idle if self.unread => ("有通知", Theme::accent_blue()),
                AgentStatus::Idle => ("空闲", Theme::text_muted()),
            }
        }
    }
}

pub fn format_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn extract_tail_preview_lines(screen: Option<&TerminalScreen>) -> Vec<String> {
    let Some(scr) = screen else {
        return Vec::new();
    };
    let text = extract_screen_text(&scr.rows_data, 16);
    let non_empty: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let start = non_empty.len().saturating_sub(3);
    non_empty[start..]
        .iter()
        .map(|l| {
            let trimmed = l.trim();
            if trimmed.chars().count() > 88 {
                let mut s: String = trimmed.chars().take(87).collect();
                s.push('…');
                s
            } else {
                trimmed.to_string()
            }
        })
        .collect()
}

fn workspace_primary_pane_id(
    state: &DaemonStateSnapshot,
    workspace_id: WorkspaceId,
) -> Option<PaneId> {
    if let Some(ws) = state.workspaces.iter().find(|w| w.id == workspace_id) {
        if let Some(tab) = ws.tabs.iter().find(|t| t.id == ws.active_tab) {
            return Some(tab.active_pane);
        }
        if let Some(tab) = ws.tabs.first() {
            return Some(tab.active_pane);
        }
    }
    state
        .panes
        .iter()
        .find(|p| p.workspace_id == workspace_id)
        .map(|p| p.id)
}

/// Returns true if `pane` specifically owns a pending AI approval/pause prompt.
/// Command-approval actions bind to their exact target `pane_id`; workspace-level
/// approvals (patch/read/MCP/step-limit) bind only to the workspace's active pane so
/// multi-pane workspaces are never over-counted in the attention badge.
fn pane_has_pending_ai_approval(
    pane: &PaneInfo,
    state: &DaemonStateSnapshot,
    ai_sessions: &HashMap<WorkspaceId, WorkspaceAgentSession>,
) -> bool {
    let Some(pending) = ai_sessions
        .get(&pane.workspace_id)
        .and_then(|s| s.pending_action.as_ref())
    else {
        return false;
    };
    match pending {
        PendingAgentAction::Approval {
            target:
                ApprovalTarget::RunCommand { pane_id, .. }
                | ApprovalTarget::ProcessControl { pane_id, .. },
            ..
        } => *pane_id == pane.id,
        PendingAgentAction::Approval { .. } | PendingAgentAction::PlanApproval { .. } => {
            workspace_primary_pane_id(state, pane.workspace_id) == Some(pane.id)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MissionControlFilter {
    #[default]
    Attention,
    Running,
    Errors,
    All,
}

impl MissionControlFilter {
    pub const ALL: [Self; 4] = [Self::Attention, Self::Running, Self::Errors, Self::All];

    pub fn label(self) -> &'static str {
        match self {
            Self::Attention => "待关注",
            Self::Running => "运行中进程",
            Self::Errors => "报错失败",
            Self::All => "全部终端",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Attention => Self::Running,
            Self::Running => Self::Errors,
            Self::Errors => Self::All,
            Self::All => Self::Attention,
        }
    }

    pub fn matches(self, entry: &MissionControlEntry) -> bool {
        match self {
            Self::Attention => entry.needs_attention(),
            Self::Running => {
                entry.active_command.is_some()
                    || entry.process.is_some()
                    || entry.status == AgentStatus::Running
            }
            Self::Errors => entry.status == AgentStatus::Error,
            Self::All => true,
        }
    }
}

pub fn collect_mission_control_entries(
    state: &DaemonStateSnapshot,
    screens: &HashMap<PaneId, Arc<TerminalScreen>>,
    ai_sessions: &HashMap<WorkspaceId, WorkspaceAgentSession>,
    pane_status_since: &HashMap<PaneId, (AgentStatus, Instant)>,
    now: Instant,
    show_all: bool,
) -> Vec<MissionControlEntry> {
    let filter = if show_all {
        MissionControlFilter::All
    } else {
        MissionControlFilter::Attention
    };
    collect_mission_control_entries_filtered(
        state,
        screens,
        ai_sessions,
        pane_status_since,
        now,
        filter,
    )
}

pub fn collect_mission_control_entries_filtered(
    state: &DaemonStateSnapshot,
    screens: &HashMap<PaneId, Arc<TerminalScreen>>,
    ai_sessions: &HashMap<WorkspaceId, WorkspaceAgentSession>,
    pane_status_since: &HashMap<PaneId, (AgentStatus, Instant)>,
    now: Instant,
    filter: MissionControlFilter,
) -> Vec<MissionControlEntry> {
    let empty_pane_sessions = HashMap::new();
    collect_mission_control_entries_with_inline(
        state,
        screens,
        ai_sessions,
        &empty_pane_sessions,
        pane_status_since,
        now,
        filter,
    )
}

pub fn collect_mission_control_entries_with_inline(
    state: &DaemonStateSnapshot,
    screens: &HashMap<PaneId, Arc<TerminalScreen>>,
    ai_sessions: &HashMap<WorkspaceId, WorkspaceAgentSession>,
    pane_ai_sessions: &HashMap<PaneId, WorkspaceAgentSession>,
    pane_status_since: &HashMap<PaneId, (AgentStatus, Instant)>,
    now: Instant,
    filter: MissionControlFilter,
) -> Vec<MissionControlEntry> {
    let mut ws_to_top: HashMap<WorkspaceId, (TabId, String)> = HashMap::new();
    for top in &state.top_tabs {
        for wid in &top.workspace_ids {
            ws_to_top.insert(*wid, (top.id, top.title.clone()));
        }
    }
    let ws_names: HashMap<WorkspaceId, String> = state
        .workspaces
        .iter()
        .map(|w| (w.id, w.name.clone()))
        .collect();

    let mut entries = Vec::new();
    let mut seen_panes: HashSet<PaneId> = HashSet::new();
    for pane in &state.panes {
        if !seen_panes.insert(pane.id) {
            continue;
        }
        let (top_tab_id, top_tab_title) = ws_to_top
            .get(&pane.workspace_id)
            .map(|(tid, title)| (Some(*tid), title.clone()))
            .unwrap_or_else(|| (None, "未分组".to_string()));
        let workspace_name = ws_names
            .get(&pane.workspace_id)
            .cloned()
            .unwrap_or_else(|| "Workspace".to_string());
        let inline_sess = pane_ai_sessions.get(&pane.id);
        let inline_pending = inline_sess.is_some_and(|s| s.pending_action.is_some());
        let inline_running = inline_sess.is_some_and(|s| s.is_running());
        let pending_ai_approval =
            inline_pending || pane_has_pending_ai_approval(pane, state, ai_sessions);
        let elapsed_secs = pane_status_since
            .get(&pane.id)
            .map(|(_, since)| now.saturating_duration_since(*since).as_secs())
            .unwrap_or(0);
        let tail_lines =
            extract_tail_preview_lines(screens.get(&pane.id).map(|arc| arc.as_ref()));

        let active_command = pane.active_block.as_ref().map(|b| b.command.clone());
        let process = pane.active_block.as_ref().and_then(|b| b.process.clone());
        let effective_status = if inline_running && pane.agent_status == AgentStatus::Idle {
            AgentStatus::Running
        } else {
            pane.agent_status
        };
        let status_message = if pane.status_message.is_none() && inline_running {
            Some("内联 AI 执行中".to_string())
        } else {
            pane.status_message.clone()
        };

        let entry = MissionControlEntry {
            top_tab_id,
            top_tab_title,
            workspace_id: pane.workspace_id,
            workspace_name,
            pane_id: pane.id,
            pane_title: pane.title.clone(),
            shell_name: pane.shell.name.clone(),
            status: effective_status,
            status_message,
            unread: pane.unread,
            pending_ai_approval,
            elapsed_secs,
            tail_lines,
            active_command,
            process,
        };
        if filter.matches(&entry) {
            entries.push(entry);
        }
    }

    entries.sort_by(|a, b| {
        a.priority_rank()
            .cmp(&b.priority_rank())
            .then_with(|| b.elapsed_secs.cmp(&a.elapsed_secs))
            .then_with(|| a.workspace_name.cmp(&b.workspace_name))
            .then_with(|| a.pane_id.to_string().cmp(&b.pane_id.to_string()))
    });
    entries
}

pub fn count_attention_panes(
    state: &DaemonStateSnapshot,
    ai_sessions: &HashMap<WorkspaceId, WorkspaceAgentSession>,
) -> usize {
    let empty_pane_sessions = HashMap::new();
    count_attention_panes_with_inline(state, ai_sessions, &empty_pane_sessions)
}

pub fn count_attention_panes_with_inline(
    state: &DaemonStateSnapshot,
    ai_sessions: &HashMap<WorkspaceId, WorkspaceAgentSession>,
    pane_ai_sessions: &HashMap<PaneId, WorkspaceAgentSession>,
) -> usize {
    state
        .panes
        .iter()
        .filter(|pane| {
            let inline_pending = pane_ai_sessions
                .get(&pane.id)
                .is_some_and(|s| s.pending_action.is_some());
            let pending_ai =
                inline_pending || pane_has_pending_ai_approval(pane, state, ai_sessions);
            pending_ai
                || matches!(
                    pane.agent_status,
                    AgentStatus::WaitingInput | AgentStatus::Error
                )
                || pane.unread
        })
        .count()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissionControlKeyOutcome {
    Consumed,
    Close,
    ToggleFilter,
    Jump(Box<MissionControlEntry>),
}

#[derive(Default, Clone)]
pub struct MissionControlState {
    pub open: bool,
    pub show_all: bool,
    pub filter: MissionControlFilter,
    pub selected_idx: usize,
    pub entries: Vec<MissionControlEntry>,
    pub scroll_handle: ScrollHandle,
}

impl MissionControlState {
    pub fn open_with(&mut self, entries: Vec<MissionControlEntry>, show_all: bool) {
        let filter = if show_all {
            MissionControlFilter::All
        } else {
            MissionControlFilter::Attention
        };
        self.open_with_filter(entries, filter);
    }

    pub fn open_with_filter(
        &mut self,
        entries: Vec<MissionControlEntry>,
        filter: MissionControlFilter,
    ) {
        self.open = true;
        self.filter = filter;
        self.show_all = filter == MissionControlFilter::All;
        self.entries = entries;
        if self.selected_idx >= self.entries.len() {
            self.selected_idx = 0;
        }
    }

    pub fn refresh_entries(&mut self, entries: Vec<MissionControlEntry>) {
        if !self.open {
            return;
        }
        let selected_pane = self.entries.get(self.selected_idx).map(|e| e.pane_id);
        self.entries = entries;
        if let Some(pid) = selected_pane
            && let Some(new_idx) = self.entries.iter().position(|e| e.pane_id == pid)
        {
            self.selected_idx = new_idx;
        } else if self.selected_idx >= self.entries.len() {
            self.selected_idx = 0;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.entries.clear();
        self.selected_idx = 0;
    }

    pub fn handle_key(&mut self, key: &str, ctrl: bool, alt: bool) -> MissionControlKeyOutcome {
        if ctrl || alt {
            return MissionControlKeyOutcome::Consumed;
        }
        match key.to_ascii_lowercase().as_str() {
            "escape" => {
                self.close();
                MissionControlKeyOutcome::Close
            }
            "tab" => {
                self.selected_idx = 0;
                MissionControlKeyOutcome::ToggleFilter
            }
            "down" | "arrowdown" | "j" => {
                if !self.entries.is_empty() {
                    self.selected_idx = (self.selected_idx + 1) % self.entries.len();
                    self.scroll_handle.scroll_to_item(self.selected_idx);
                }
                MissionControlKeyOutcome::Consumed
            }
            "up" | "arrowup" | "k" => {
                if !self.entries.is_empty() {
                    self.selected_idx = if self.selected_idx == 0 {
                        self.entries.len() - 1
                    } else {
                        self.selected_idx - 1
                    };
                    self.scroll_handle.scroll_to_item(self.selected_idx);
                }
                MissionControlKeyOutcome::Consumed
            }
            "enter" => {
                if let Some(entry) = self.entries.get(self.selected_idx).cloned() {
                    self.close();
                    MissionControlKeyOutcome::Jump(Box::new(entry))
                } else {
                    self.close();
                    MissionControlKeyOutcome::Close
                }
            }
            _ => MissionControlKeyOutcome::Consumed,
        }
    }
}

pub fn render_mission_control_modal(
    mc: &MissionControlState,
    attention_count: usize,
    total_panes: usize,
    mono_font: &str,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let mono = SharedString::from(mono_font.to_string());
    let entries = mc.entries.clone();
    let selected_idx = mc.selected_idx;
    let active_filter = mc.filter;

    div()
        .id("mission-control-backdrop")
        .absolute()
        .inset_0()
        .bg(gpui::rgba(0x090b10cc))
        .flex()
        .items_start()
        .justify_center()
        .pt(px(56.0))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_mission_control(window, cx);
            }),
        )
        .child(
            div()
                .id("mission-control-card")
                .w(px(700.0))
                .max_h(px(560.0))
                .rounded(px(12.0))
                .bg(Theme::bg_sidebar())
                .border_1()
                .border_color(Theme::border_focus())
                .shadow_lg()
                .flex()
                .flex_col()
                .overflow_hidden()
                .font_family(Theme::UI_FONT_FAMILY)
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                // Header
                .child(
                    div()
                        .px(px(14.0))
                        .py(px(10.0))
                        .border_b_1()
                        .border_color(Theme::border_subtle())
                        .bg(Theme::bg_titlebar())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::text_primary())
                                        .child("◎ 进程与 Agent 总控台 (Mission Control)"),
                                )
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .bg(if attention_count > 0 {
                                            Theme::status_waiting()
                                        } else {
                                            Theme::bg_card()
                                        })
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if attention_count > 0 {
                                            Theme::bg_canvas()
                                        } else {
                                            Theme::text_secondary()
                                        })
                                        .child(format!("待关注 {attention_count} / 共 {total_panes}")),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(Theme::text_muted())
                                        .child("Tab 循环切换分组"),
                                )
                                .child(
                                    div()
                                        .id("btn-mc-close")
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .cursor_pointer()
                                        .text_sm()
                                        .text_color(Theme::text_muted())
                                        .hover(|s| s.text_color(Theme::text_primary()))
                                        .child("×")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_mission_control(window, cx);
                                        })),
                                ),
                        ),
                )
                // 4-tab filter strip: 待关注 / 运行中进程 / 报错失败 / 全部终端
                .child(
                    div()
                        .px(px(14.0))
                        .py(px(6.0))
                        .border_b_1()
                        .border_color(Theme::border_subtle())
                        .bg(Theme::bg_sidebar())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .children(MissionControlFilter::ALL.into_iter().map(|tab| {
                            let is_cur = tab == active_filter;
                            div()
                                .id(SharedString::from(format!("btn-mc-tab-{}", tab.label())))
                                .cursor_pointer()
                                .px(px(9.0))
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .bg(if is_cur {
                                    Theme::accent_blue()
                                } else {
                                    Theme::bg_card()
                                })
                                .border_1()
                                .border_color(if is_cur {
                                    Theme::accent_blue()
                                } else {
                                    Theme::border_subtle()
                                })
                                .text_xs()
                                .font_weight(if is_cur {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if is_cur {
                                    Theme::bg_canvas()
                                } else {
                                    Theme::text_secondary()
                                })
                                .hover(|s| {
                                    if is_cur {
                                        s
                                    } else {
                                        s.bg(Theme::bg_card_hover())
                                            .text_color(Theme::text_primary())
                                    }
                                })
                                .child(tab.label())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_mission_control_filter(tab, cx);
                                }))
                        })),
                )
                // Cards list
                .child(
                    div()
                        .id("mission-control-scroll")
                        .track_scroll(&mc.scroll_handle)
                        .flex_1()
                        .min_h(px(160.0))
                        .max_h(px(450.0))
                        .overflow_y_scroll()
                        .p(px(10.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .when(entries.is_empty(), |el| {
                            el.child(
                                div()
                                    .p(px(24.0))
                                    .rounded(px(8.0))
                                    .bg(Theme::bg_card())
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_xs()
                                    .child(
                                        div()
                                            .text_color(Theme::status_completed())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(match active_filter {
                                                MissionControlFilter::All => "当前没有活跃终端分屏",
                                                MissionControlFilter::Running => "当前没有正在运行的前台进程",
                                                MissionControlFilter::Errors => "✓ 当前没有报错失败的分屏",
                                                MissionControlFilter::Attention => {
                                                    "✓ 所有顶部 Tab 与工作区均运行正常，暂无待处理 Agent"
                                                }
                                            }),
                                    )
                                    .when(
                                        active_filter != MissionControlFilter::All && total_panes > 0,
                                        |e| {
                                            e.child(
                                                div()
                                                    .text_color(Theme::text_muted())
                                                    .child("按 Tab 或点击上方分组标签切换查看其他进程与终端"),
                                            )
                                        },
                                    ),
                            )
                        })
                        .children(entries.into_iter().enumerate().map(|(idx, entry)| {
                            let is_sel = idx == selected_idx;
                            let (badge_text, badge_color) = entry.status_badge();
                            let elapsed = format_elapsed(entry.elapsed_secs);
                            let jump_entry = entry.clone();
                            let mono_c = mono.clone();
                            div()
                                .id(SharedString::from(format!("mc-entry-{idx}")))
                                .p(px(10.0))
                                .rounded(px(8.0))
                                .cursor_pointer()
                                .bg(if is_sel {
                                    Theme::bg_card_active()
                                } else {
                                    Theme::bg_card()
                                })
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .border_1()
                                .border_color(if is_sel {
                                    Theme::border_focus()
                                } else if entry.needs_attention() {
                                    badge_color
                                } else {
                                    Theme::border_subtle()
                                })
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.jump_to_mission_control_entry(
                                        jump_entry.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .text_xs()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .px(px(5.0))
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(badge_color)
                                                        .text_color(Theme::bg_canvas())
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .child(badge_text),
                                                )
                                                .child(
                                                    div()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(Theme::text_primary())
                                                        .whitespace_nowrap()
                                                        .child(format!(
                                                            "{} / {}",
                                                            entry.top_tab_title,
                                                            entry.workspace_name
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_color(Theme::text_muted())
                                                        .whitespace_nowrap()
                                                        .child(format!(
                                                            "#{} · {} · {}",
                                                            entry.pane_id.short(),
                                                            entry.shell_name,
                                                            entry.pane_title
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_color(Theme::text_muted())
                                                .child(format!("⏱ {elapsed}")),
                                        ),
                                )
                                .when_some(entry.status_message.clone(), |el, msg| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(badge_color)
                                            .child(msg),
                                    )
                                })
                                .when(
                                    entry.active_command.is_some()
                                        || entry.process.is_some()
                                        || entry.status == AgentStatus::Running,
                                    |el| {
                                        let pane_id = entry.pane_id;
                                        let cmd_opt = entry.active_command.clone();
                                        let proc_opt = entry.process.clone();
                                        let mono_cmd = mono_c.clone();
                                        el.child(
                                            div()
                                                .px(px(7.0))
                                                .py(px(4.0))
                                                .rounded(px(5.0))
                                                .bg(Theme::bg_sidebar())
                                                .border_1()
                                                .border_color(Theme::border_subtle())
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(6.0))
                                                .text_xs()
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .overflow_hidden()
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap(px(6.0))
                                                        .when_some(cmd_opt, |row, cmd| {
                                                            row.child(
                                                                div()
                                                                    .min_w_0()
                                                                    .overflow_hidden()
                                                                    .whitespace_nowrap()
                                                                    .font_family(mono_cmd)
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_color(Theme::text_primary())
                                                                    .child(format!("$ {cmd}")),
                                                            )
                                                        })
                                                        .when_some(proc_opt, |row, p| {
                                                            let mem =
                                                                format_memory_bytes(p.memory_bytes);
                                                            let mut r = row
                                                                .child(
                                                                    div()
                                                                        .flex_shrink_0()
                                                                        .text_color(
                                                                            Theme::text_secondary(),
                                                                        )
                                                                        .child(format!(
                                                                            "{} #{}",
                                                                            p.name, p.pid
                                                                        )),
                                                                )
                                                                .when(!mem.is_empty(), |x| {
                                                                    x.child(
                                                                        div()
                                                                            .flex_shrink_0()
                                                                            .text_color(
                                                                                Theme::text_muted(),
                                                                            )
                                                                            .child(mem),
                                                                    )
                                                                });
                                                            for port in
                                                                p.listening_ports.into_iter().take(3)
                                                            {
                                                                let url = format!(
                                                                    "http://localhost:{port}"
                                                                );
                                                                r = r.child(
                                                                    div()
                                                                        .id(SharedString::from(
                                                                            format!(
                                                                                "mc-port-{idx}-{port}"
                                                                            ),
                                                                        ))
                                                                        .flex_shrink_0()
                                                                        .cursor_pointer()
                                                                        .px(px(5.0))
                                                                        .rounded(px(4.0))
                                                                        .bg(Theme::bg_canvas())
                                                                        .border_1()
                                                                        .border_color(
                                                                            Theme::accent_blue(),
                                                                        )
                                                                        .text_color(
                                                                            Theme::accent_blue(),
                                                                        )
                                                                        .child(format!(":{port} ↗"))
                                                                        .on_mouse_down(
                                                                            MouseButton::Left,
                                                                            |_, _, cx| {
                                                                                cx.stop_propagation();
                                                                            },
                                                                        )
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                cx.stop_propagation();
                                                                                if !win32_window::open_external_url(&url) {
                                                                                    this.show_toast("无法打开端口链接", cx);
                                                                                }
                                                                            },
                                                                        )),
                                                                );
                                                            }
                                                            r
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap(px(4.0))
                                                        .child(
                                                            div()
                                                                .id(SharedString::from(format!(
                                                                    "mc-stop-{idx}"
                                                                )))
                                                                .cursor_pointer()
                                                                .px(px(5.0))
                                                                .py(px(1.0))
                                                                .rounded(px(4.0))
                                                                .bg(Theme::bg_card())
                                                                .text_color(Theme::status_waiting())
                                                                .hover(|s| {
                                                                    s.bg(Theme::bg_card_hover())
                                                                })
                                                                .child("■ 停止")
                                                                .on_mouse_down(
                                                                    MouseButton::Left,
                                                                    |_, _, cx| {
                                                                        cx.stop_propagation();
                                                                    },
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        this.stop_pane_process(
                                                                            pane_id, false, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .id(SharedString::from(format!(
                                                                    "mc-kill-{idx}"
                                                                )))
                                                                .cursor_pointer()
                                                                .px(px(5.0))
                                                                .py(px(1.0))
                                                                .rounded(px(4.0))
                                                                .bg(Theme::bg_card())
                                                                .text_color(Theme::status_error())
                                                                .hover(|s| {
                                                                    s.bg(Theme::bg_card_hover())
                                                                })
                                                                .child("☠ 强杀")
                                                                .on_mouse_down(
                                                                    MouseButton::Left,
                                                                    |_, _, cx| {
                                                                        cx.stop_propagation();
                                                                    },
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        this.stop_pane_process(
                                                                            pane_id, true, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .id(SharedString::from(format!(
                                                                    "mc-restart-{idx}"
                                                                )))
                                                                .cursor_pointer()
                                                                .px(px(5.0))
                                                                .py(px(1.0))
                                                                .rounded(px(4.0))
                                                                .bg(Theme::bg_card())
                                                                .text_color(Theme::accent_blue())
                                                                .hover(|s| {
                                                                    s.bg(Theme::bg_card_hover())
                                                                })
                                                                .child("↻ 重启")
                                                                .on_mouse_down(
                                                                    MouseButton::Left,
                                                                    |_, _, cx| {
                                                                        cx.stop_propagation();
                                                                    },
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.stop_propagation();
                                                                        this.rerun_block_command(
                                                                            pane_id, None, cx,
                                                                        );
                                                                    },
                                                                )),
                                                        ),
                                                ),
                                        )
                                    },
                                )
                                .when(!entry.tail_lines.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .p(px(6.0))
                                            .rounded(px(5.0))
                                            .bg(Theme::bg_canvas())
                                            .font_family(mono_c)
                                            .text_xs()
                                            .text_color(Theme::text_secondary())
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.0))
                                            .children(entry.tail_lines.into_iter().map(|line| {
                                                div().whitespace_nowrap().child(line)
                                            })),
                                    )
                                })
                        })),
                )
                // Footer shortcuts hint
                .child(
                    div()
                        .px(px(14.0))
                        .py(px(7.0))
                        .border_t_1()
                        .border_color(Theme::border_subtle())
                        .bg(Theme::bg_titlebar())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .child("↑↓ 选择 · Enter 跨 Tab 直达聚焦 · Tab 切换待关注/全部 · Esc 关闭")
                        .child("快捷键 Ctrl+Shift+M"),
                ),
        )
}
