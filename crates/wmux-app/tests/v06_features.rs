use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wmux_app::config::{AppAction, AppConfig, KeyOutcome, KeyStroke, KeymapRouter, Modifiers};
use wmux_app::ui::ai_session::{
    ApprovalTarget, CommandWaitMode, PendingAgentAction, ToolExecutionQueue, WorkspaceAgentSession,
};
use wmux_app::ui::mission_control::{
    MissionControlKeyOutcome, MissionControlState, collect_mission_control_entries,
    count_attention_panes, format_elapsed,
};
use wmux_app::ui::workspace_dialogs::{
    DialogCommand, DialogKeyOutcome, NewWorkspaceField, WorkspaceDialogController,
};
use wmux_protocol::ipc::DaemonStateSnapshot;
use wmux_protocol::layout::SplitTree;
use wmux_protocol::model::{
    AgentStatus, CellFlags, CursorSnapshot, PaneId, PaneInfo, PaneLifecycle, Rgb, ShellProfile,
    TabId, TabInfo, TerminalCell, TerminalScreen, TopTabInfo, WorkspaceId, WorkspaceInfo,
};

fn make_shell() -> ShellProfile {
    ShellProfile {
        id: "pwsh".to_string(),
        name: "PowerShell 7".to_string(),
        program: "pwsh.exe".to_string(),
        args: vec![],
        env: vec![],
    }
}

fn make_screen(pane_id: PaneId, lines: &[&str]) -> Arc<TerminalScreen> {
    let rows_data = lines
        .iter()
        .map(|line| {
            line.chars()
                .map(|ch| TerminalCell {
                    ch,
                    fg: Rgb::new(255, 255, 255),
                    bg: Rgb::new(0, 0, 0),
                    flags: CellFlags::default(),
                })
                .collect()
        })
        .collect();
    Arc::new(TerminalScreen {
        pane_id,
        seq: 1,
        cols: 80,
        rows: lines.len().max(1) as u16,
        display_offset: 0,
        history_size: 0,
        cursor: CursorSnapshot {
            col: 0,
            row: 0,
            visible: true,
        },
        bracketed_paste: false,
        alt_screen: false,
        active_start_row: None,
        title: String::new(),
        rows_data,
    })
}

#[test]
fn mission_control_aggregates_across_top_tabs_prioritizes_and_handles_keyboard() {
    let top1 = TabId::new();
    let top2 = TabId::new();
    let ws1 = WorkspaceId::new();
    let ws2 = WorkspaceId::new();
    let ws3 = WorkspaceId::new();
    let tab1 = TabId::new();
    let tab2 = TabId::new();
    let tab3 = TabId::new();
    let p_idle = PaneId::new();
    let p_err = PaneId::new();
    let p_wait = PaneId::new();
    let p_done_unread = PaneId::new();

    let state = DaemonStateSnapshot {
        active_top_tab: Some(top1),
        top_tabs: vec![
            TopTabInfo {
                id: top1,
                title: "Tab-Backend".to_string(),
                active_workspace: Some(ws1),
                workspace_ids: vec![ws1, ws2],
            },
            TopTabInfo {
                id: top2,
                title: "Tab-Frontend".to_string(),
                active_workspace: Some(ws3),
                workspace_ids: vec![ws3],
            },
        ],
        active_workspace: Some(ws1),
        workspaces: vec![
            WorkspaceInfo {
                id: ws1,
                name: "API".to_string(),
                active_tab: tab1,
                tabs: vec![TabInfo {
                    id: tab1,
                    workspace_id: ws1,
                    title: "API".to_string(),
                    active_pane: p_idle,
                    layout: SplitTree::single(p_idle),
                }],
                cwd: None,
                git: None,
                agent_status: AgentStatus::Idle,
                status_message: None,
                unread_count: 0,
                dormant: false,
            },
            WorkspaceInfo {
                id: ws2,
                name: "Worker".to_string(),
                active_tab: tab2,
                tabs: vec![TabInfo {
                    id: tab2,
                    workspace_id: ws2,
                    title: "Worker".to_string(),
                    active_pane: p_err,
                    layout: SplitTree::single(p_err),
                }],
                cwd: None,
                git: None,
                agent_status: AgentStatus::Error,
                status_message: Some("tests failed".to_string()),
                unread_count: 1,
                dormant: false,
            },
            WorkspaceInfo {
                id: ws3,
                name: "WebUI".to_string(),
                active_tab: tab3,
                tabs: vec![TabInfo {
                    id: tab3,
                    workspace_id: ws3,
                    title: "WebUI".to_string(),
                    active_pane: p_wait,
                    layout: SplitTree::single(p_wait),
                }],
                cwd: None,
                git: None,
                agent_status: AgentStatus::WaitingInput,
                status_message: Some("Approve diff?".to_string()),
                unread_count: 1,
                dormant: false,
            },
        ],
        panes: vec![
            PaneInfo {
                id: p_idle,
                tab_id: tab1,
                workspace_id: ws1,
                title: "shell".to_string(),
                cwd: None,
                shell: make_shell(),
                lifecycle: PaneLifecycle::Running,
                agent_status: AgentStatus::Idle,
                status_message: None,
                unread: false,
                cols: 80,
                rows: 24,
                active_block: None,
            },
            PaneInfo {
                id: p_err,
                tab_id: tab2,
                workspace_id: ws2,
                title: "cargo test".to_string(),
                cwd: None,
                shell: make_shell(),
                lifecycle: PaneLifecycle::Running,
                agent_status: AgentStatus::Error,
                status_message: Some("exit 101".to_string()),
                unread: false,
                cols: 80,
                rows: 24,
                active_block: None,
            },
            PaneInfo {
                id: p_wait,
                tab_id: tab3,
                workspace_id: ws3,
                title: "claude".to_string(),
                cwd: None,
                shell: make_shell(),
                lifecycle: PaneLifecycle::Running,
                agent_status: AgentStatus::WaitingInput,
                status_message: Some("等待确认".to_string()),
                unread: true,
                cols: 80,
                rows: 24,
                active_block: None,
            },
            PaneInfo {
                id: p_done_unread,
                tab_id: tab3,
                workspace_id: ws3,
                title: "build".to_string(),
                cwd: None,
                shell: make_shell(),
                lifecycle: PaneLifecycle::Running,
                agent_status: AgentStatus::Completed,
                status_message: Some("built ok".to_string()),
                unread: true,
                cols: 80,
                rows: 24,
                active_block: None,
            },
        ],
    };

    let mut screens = HashMap::new();
    screens.insert(
        p_wait,
        make_screen(p_wait, &["line 1", "line 2", "line 3", "line 4", ""]),
    );

    let mut ai_sessions: HashMap<WorkspaceId, WorkspaceAgentSession> = HashMap::new();
    let s1 = WorkspaceAgentSession {
        pending_action: Some(PendingAgentAction::Approval {
            call_id: "c1".to_string(),
            target: ApprovalTarget::RunCommand {
                pane_id: p_idle,
                pane_label: "#1".to_string(),
                command: "cargo test".to_string(),
                wait_mode: CommandWaitMode::Completion,
                risk: wmux_app::ai::RiskLevel::Caution,
                snapshot: None,
            },
            queue: ToolExecutionQueue {
                run_id: 1,
                auto_steps_used: 0,
                tools_downgraded: false,
                pending_calls: Default::default(),
                approved_current: false,
            },
        }),
        ..WorkspaceAgentSession::default()
    };
    ai_sessions.insert(ws1, s1);

    let now = Instant::now();
    let mut since = HashMap::new();
    since.insert(p_wait, (AgentStatus::WaitingInput, now - Duration::from_secs(95)));
    since.insert(p_err, (AgentStatus::Error, now - Duration::from_secs(30)));

    // All 4 panes need attention here because ws1 has a pending AI approval!
    assert_eq!(count_attention_panes(&state, &ai_sessions), 4);
    assert_eq!(format_elapsed(95), "1m 35s");

    // Without ws1 AI pending approval, only 3 panes need attention (p_idle is filtered out).
    let entries = collect_mission_control_entries(&state, &screens, &HashMap::new(), &since, now, false);
    assert_eq!(entries.len(), 3);
    // Priority order: WaitingInput (0) -> Error (1) -> Completed+Unread (2)
    assert_eq!(entries[0].pane_id, p_wait);
    assert_eq!(entries[0].top_tab_id, Some(top2));
    assert_eq!(entries[0].top_tab_title, "Tab-Frontend");
    assert_eq!(entries[0].tail_lines, vec!["line 2", "line 3", "line 4"]);
    assert_eq!(entries[1].pane_id, p_err);
    assert_eq!(entries[2].pane_id, p_done_unread);

    // Keyboard flow: Down -> Enter jumps to second entry (`p_err`);
    // Tab returns ToggleFilter WITHOUT double-flipping `show_all`; Ctrl+J is ignored.
    let mut mc = MissionControlState::default();
    mc.open_with(entries, false);
    assert!(!mc.show_all);
    assert_eq!(
        mc.handle_key("tab", false, false),
        MissionControlKeyOutcome::ToggleFilter
    );
    assert!(
        !mc.show_all,
        "handle_key(tab) must not mutate show_all directly to prevent double-toggle with toggle_mission_control_filter"
    );
    assert_eq!(
        mc.handle_key("j", true, false),
        MissionControlKeyOutcome::Consumed
    );
    assert_eq!(mc.selected_idx, 0, "Ctrl+J must not move selection");
    assert_eq!(
        mc.handle_key("down", false, false),
        MissionControlKeyOutcome::Consumed
    );
    assert_eq!(mc.selected_idx, 1);
    match mc.handle_key("enter", false, false) {
        MissionControlKeyOutcome::Jump(e) => assert_eq!(e.pane_id, p_err),
        other => panic!("expected Jump, got {other:?}"),
    }
    assert!(!mc.open);

    // Multi-pane workspace with a single RunCommand pending approval MUST count as 1, not N.
    let mut multi_state = state.clone();
    let p_ws1_second = PaneId::new();
    multi_state.panes.push(PaneInfo {
        id: p_ws1_second,
        tab_id: tab1,
        workspace_id: ws1,
        title: "shell-2".to_string(),
        cwd: None,
        shell: make_shell(),
        lifecycle: PaneLifecycle::Running,
        agent_status: AgentStatus::Idle,
        status_message: None,
        unread: false,
        cols: 80,
        rows: 24,
        active_block: None,
    });
    assert_eq!(
        count_attention_panes(&multi_state, &ai_sessions),
        4,
        "second idle pane in ws1 must not inherit p_idle's RunCommand approval"
    );

    // Shortcut Ctrl+Shift+M maps to ToggleMissionControl
    let mut router = KeymapRouter::new(&AppConfig::default());
    assert_eq!(
        router.handle_key(&KeyStroke::new("m", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::ToggleMissionControl)
    );
}

#[test]
fn new_workspace_dialog_tabs_into_worktree_branch_and_submits_it() {
    let mut dlg = WorkspaceDialogController::default();
    dlg.open_new_workspace(r"E:\repo".to_string());
    assert_eq!(dlg.active_new_workspace_field(), Some(NewWorkspaceField::Cwd));

    // Tab -> Name -> Tab -> WorktreeBranch
    let _ = dlg.handle_key("tab", false, false);
    assert_eq!(dlg.active_new_workspace_field(), Some(NewWorkspaceField::Name));
    let _ = dlg.handle_key("tab", false, false);
    assert_eq!(
        dlg.active_new_workspace_field(),
        Some(NewWorkspaceField::WorktreeBranch)
    );

    dlg.commit_text("feat/agent-2");
    match dlg.handle_key("enter", false, false) {
        DialogKeyOutcome::Submit(DialogCommand::CreateWorkspace {
            cwd,
            worktree_branch,
            ..
        }) => {
            assert_eq!(cwd.as_deref(), Some(r"E:\repo"));
            assert_eq!(worktree_branch.as_deref(), Some("feat/agent-2"));
        }
        other => panic!("unexpected dialog submit: {other:?}"),
    }
}

#[test]
fn project_trust_and_close_worktree_dialogs_enforce_safe_defaults() {
    let dir = std::env::temp_dir().join(format!("wmux_dlg_v06_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(".wmux.toml"),
        "[[panes]]\ntitle = \"Dev\"\nstartup_command = \"cargo run\"\n",
    )
    .unwrap();
    let plan = wmux_cli::project_config::LoadedProjectConfig::load_from_dir(&dir)
        .unwrap()
        .unwrap();

    // 1. ProjectTrustPrompt: Enter submits TrustAndRunProject
    let mut dlg = WorkspaceDialogController::default();
    dlg.open_project_trust_prompt(plan.clone());
    assert!(matches!(
        dlg.handle_key("enter", false, false),
        DialogKeyOutcome::Submit(DialogCommand::TrustAndRunProject(_))
    ));

    // 2. CloseWorktreePrompt (clean): Enter submits CloseWorkspaceAndWorktree { force: false }
    let ws_id = WorkspaceId::new();
    let clean_status = wmux_cli::worktree::LinkedWorktreeStatus {
        worktree_path: dir.clone(),
        main_repo_root: dir.clone(),
        branch: Some("feat/clean".to_string()),
        is_dirty: false,
        dirty_entries: Vec::new(),
    };
    dlg.open_close_worktree_prompt(ws_id, "wt:feat/clean".to_string(), clean_status);
    assert!(matches!(
        dlg.handle_key("enter", false, false),
        DialogKeyOutcome::Submit(DialogCommand::CloseWorkspaceAndWorktree { force: false, .. })
    ));

    // 3. CloseWorktreePrompt (dirty): Enter MUST default to CloseWorkspaceOnly (never delete dirty dir!)
    let dirty_status = wmux_cli::worktree::LinkedWorktreeStatus {
        worktree_path: dir.clone(),
        main_repo_root: dir.clone(),
        branch: Some("feat/dirty".to_string()),
        is_dirty: true,
        dirty_entries: vec![" M src/lib.rs".to_string()],
    };
    dlg.open_close_worktree_prompt(ws_id, "wt:feat/dirty".to_string(), dirty_status);
    assert!(matches!(
        dlg.handle_key("enter", false, false),
        DialogKeyOutcome::Submit(DialogCommand::CloseWorkspaceOnly(id)) if id == ws_id
    ));

    let _ = std::fs::remove_dir_all(&dir);
}
