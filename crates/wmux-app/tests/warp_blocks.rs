use std::collections::{HashMap, HashSet};
use std::time::Instant;
use wmux_app::ai::{
    ChatMessage, RiskLevel, build_agent_system_prompt, compact_conversation_messages,
};
use wmux_app::ai_tools::{builtin_tool_definitions, format_blocks_list, format_panes_list};
use wmux_app::config::{AppAction, AppConfig, KeyOutcome, KeyStroke, KeymapRouter, Modifiers};
use wmux_app::ui::ai_session::{
    ApprovalTarget, CommandWaitMode, PaneApprovalSnapshot, WorkspaceAgentSession,
    validate_approval_freshness,
};
use wmux_app::ui::block_state::{
    BlockLineGeometry, BlockTextPos, BlockTextSelection, MAX_EXPANDED_RENDER_LINES,
    MAX_FILTERED_RENDER_LINES, PaneBlockUiState, format_duration_ms, format_memory_bytes,
    is_error_like_line, line_matches_filter, word_bounds_in_str,
};
use wmux_app::ui::block_view::{
    BlockSlot, compute_live_slice, compute_scroll_into_view_y, compute_virtualized_range,
    count_rendered_lines, estimate_completed_block_height,
};
use wmux_app::ui::mission_control::{
    MissionControlFilter, collect_mission_control_entries,
    collect_mission_control_entries_filtered,
};
use wmux_protocol::ipc::DaemonStateSnapshot;
use wmux_protocol::layout::SplitTree;
use wmux_protocol::model::{
    AgentStatus, BlockId, BlockLine, BlockSpan, BlockState, CellFlags, CommandBlock,
    CommandBlockSummary, PaneId, PaneInfo, PaneLifecycle, PaneViewMode, ProcessTelemetry, Rgb,
    ShellProfile, TabId, TabInfo, TopTabInfo, WorkspaceId, WorkspaceInfo,
};

fn make_completed_block(pane_id: PaneId, id: u64, cmd: &str, out_line: &str) -> CommandBlock {
    CommandBlock {
        summary: CommandBlockSummary {
            id: BlockId(id),
            pane_id,
            command: cmd.to_string(),
            cwd: Some("E:\\repo".to_string()),
            git_branch: Some("main".to_string()),
            state: BlockState::Completed { exit_code: Some(0) },
            started_at_ms: 1000,
            finished_at_ms: Some(2500),
            total_lines: 1,
            truncated_head_lines: 0,
            alt_screen_used: false,
            process: None,
        },
        lines: vec![BlockLine {
            spans: vec![BlockSpan {
                text: out_line.to_string(),
                fg: Rgb::new(226, 232, 240),
                bg: Rgb::new(15, 18, 25),
                flags: CellFlags::default(),
            }],
        }],
    }
}

#[test]
fn blocks_config_and_warp_shortcuts_parse_and_route() {
    let cfg = AppConfig::from_toml(
        r#"
[blocks]
enabled_by_default = false
auto_collapse_lines = 120
max_blocks_per_pane = 80
process_probe_delay_ms = 3000
"#,
    )
    .unwrap();
    assert!(!cfg.blocks.enabled_by_default);
    assert_eq!(cfg.blocks.auto_collapse_lines, 120);
    assert_eq!(cfg.blocks.max_blocks_per_pane, 80);
    assert_eq!(cfg.blocks.process_probe_delay_ms, 3000);

    let default_cfg = AppConfig::default();
    assert!(default_cfg.blocks.enabled_by_default);
    assert_eq!(default_cfg.blocks.auto_collapse_lines, 200);

    let mut router = KeymapRouter::new(&default_cfg);
    assert_eq!(
        router.handle_key(&KeyStroke::new("k", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::TogglePaneViewMode)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("up", Modifiers::CTRL)),
        KeyOutcome::Action(AppAction::SelectPrevBlock)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("down", Modifiers::CTRL)),
        KeyOutcome::Action(AppAction::SelectNextBlock)
    );
}

#[test]
fn pane_block_ui_state_manages_upsert_telemetry_eviction_and_selection() {
    let pane_id = PaneId::new();
    let mut ui = PaneBlockUiState::new(PaneViewMode::Blocks);

    // Running block arrives first.
    let running = CommandBlock {
        summary: CommandBlockSummary {
            id: BlockId(1),
            pane_id,
            command: "npm run dev".to_string(),
            cwd: Some("E:\\repo".to_string()),
            git_branch: None,
            state: BlockState::Running,
            started_at_ms: 100,
            finished_at_ms: None,
            total_lines: 0,
            truncated_head_lines: 0,
            alt_screen_used: false,
            process: None,
        },
        lines: Vec::new(),
    };
    ui.upsert_block(running, 2);
    assert_eq!(ui.active_block.as_ref().unwrap().id, BlockId(1));

    // Telemetry updates running block.
    ui.update_telemetry(
        BlockId(1),
        Some(ProcessTelemetry {
            pid: 9001,
            name: "node.exe".to_string(),
            memory_bytes: 150 * 1024 * 1024,
            listening_ports: vec![3000],
            child_count: 2,
        }),
    );
    assert_eq!(
        ui.active_block
            .as_ref()
            .unwrap()
            .process
            .as_ref()
            .unwrap()
            .listening_ports,
        vec![3000]
    );

    // Finishing block moves it out of active into completed history.
    ui.upsert_block(make_completed_block(pane_id, 1, "npm run dev", "stopped"), 2);
    assert!(ui.active_block.is_none());
    assert_eq!(ui.blocks.len(), 1);

    // Adding 2 more blocks with max_blocks = 2 evicts block #1 cleanly.
    ui.upsert_block(make_completed_block(pane_id, 2, "cargo test", "ok"), 2);
    ui.upsert_block(make_completed_block(pane_id, 3, "git status", "clean"), 2);
    assert_eq!(ui.blocks.len(), 2);
    assert_eq!(ui.blocks[0].summary.id, BlockId(2));
    assert_eq!(ui.blocks[1].summary.id, BlockId(3));

    // Keyboard navigation walks backwards then forwards back to bottom PTY.
    assert_eq!(ui.select_prev(), Some(BlockId(3)));
    assert_eq!(ui.select_prev(), Some(BlockId(2)));
    assert_eq!(ui.select_next(), Some(BlockId(3)));
    assert_eq!(ui.select_next(), None);
    assert!(ui.pinned_to_bottom);

    assert!(is_error_like_line("error[E0308]: mismatched types"));
    assert!(is_error_like_line("编译失败：退出码 1"));
    assert!(!is_error_like_line("Compiling wmux-app v0.7.3"));
    assert_eq!(format_memory_bytes(148 * 1024 * 1024), "148 MB");
    assert_eq!(format_duration_ms(65_000), "1m 05s");
}

#[test]
fn mission_control_surfaces_active_block_command_pid_ports_and_memory() {
    let top_id = TabId::new();
    let ws_id = WorkspaceId::new();
    let tab_id = TabId::new();
    let pane_id = PaneId::new();

    let state = DaemonStateSnapshot {
        active_top_tab: Some(top_id),
        top_tabs: vec![TopTabInfo {
            id: top_id,
            title: "dev".to_string(),
            active_workspace: Some(ws_id),
            workspace_ids: vec![ws_id],
        }],
        active_workspace: Some(ws_id),
        workspaces: vec![WorkspaceInfo {
            id: ws_id,
            name: "web".to_string(),
            active_tab: tab_id,
            tabs: vec![TabInfo {
                id: tab_id,
                workspace_id: ws_id,
                title: "main".to_string(),
                active_pane: pane_id,
                layout: SplitTree::single(pane_id),
            }],
            cwd: Some("E:\\web".to_string()),
            git: None,
            agent_status: AgentStatus::Running,
            status_message: None,
            unread_count: 0,
            dormant: false,
        }],
        panes: vec![PaneInfo {
            id: pane_id,
            tab_id,
            workspace_id: ws_id,
            title: "pwsh".to_string(),
            cwd: Some("E:\\web".to_string()),
            shell: ShellProfile::default_windows(),
            lifecycle: PaneLifecycle::Running,
            agent_status: AgentStatus::Running,
            status_message: None,
            unread: false,
            cols: 120,
            rows: 36,
            active_block: Some(CommandBlockSummary {
                id: BlockId(4),
                pane_id,
                command: "pnpm dev".to_string(),
                cwd: Some("E:\\web".to_string()),
                git_branch: Some("feat/ui".to_string()),
                state: BlockState::Running,
                started_at_ms: 1000,
                finished_at_ms: None,
                total_lines: 0,
                truncated_head_lines: 0,
                alt_screen_used: false,
                process: Some(ProcessTelemetry {
                    pid: 5120,
                    name: "node.exe".to_string(),
                    memory_bytes: 210 * 1024 * 1024,
                    listening_ports: vec![5173],
                    child_count: 3,
                }),
            }),
        }],
    };

    let entries = collect_mission_control_entries(
        &state,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        Instant::now(),
        true,
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].active_command.as_deref(), Some("pnpm dev"));
    let proc = entries[0].process.as_ref().expect("expected process telemetry");
    assert_eq!(proc.pid, 5120);
    assert_eq!(proc.name, "node.exe");
    assert_eq!(proc.listening_ports, vec![5173]);

    // 4-tab Mission Control filters: Running includes our active node pane, Errors excludes it.
    let running_only = collect_mission_control_entries_filtered(
        &state,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        Instant::now(),
        MissionControlFilter::Running,
    );
    assert_eq!(running_only.len(), 1);
    let errors_only = collect_mission_control_entries_filtered(
        &state,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        Instant::now(),
        MissionControlFilter::Errors,
    );
    assert!(errors_only.is_empty());
    assert_eq!(
        MissionControlFilter::Attention.next(),
        MissionControlFilter::Running
    );
    assert_eq!(
        MissionControlFilter::Running.next(),
        MissionControlFilter::Errors
    );
    assert_eq!(
        MissionControlFilter::Errors.next(),
        MissionControlFilter::All
    );
    assert_eq!(
        MissionControlFilter::All.next(),
        MissionControlFilter::Attention
    );
}

#[test]
fn block_card_character_selection_supports_multiline_reverse_drag_cjk_and_word_bounds() {
    let pane_id = PaneId::new();
    let mut block = make_completed_block(pane_id, 10, "cargo test", "Hello 世界!");
    block.lines.push(BlockLine {
        spans: vec![BlockSpan {
            text: "second_line ok".to_string(),
            fg: Rgb::new(226, 232, 240),
            bg: Rgb::new(15, 18, 25),
            flags: CellFlags::default(),
        }],
    });

    // Reverse drag from line 1 col 6 back to line 0 col 6 ("世界!\nsecond").
    let sel = BlockTextSelection {
        block_id: BlockId(10),
        start: BlockTextPos::new(1, 6),
        end: BlockTextPos::new(0, 6),
    };
    assert_eq!(sel.line_char_range(BlockId(10), 0, 9), Some((6, 9)));
    assert_eq!(sel.line_char_range(BlockId(10), 1, 14), Some((0, 6)));
    assert_eq!(sel.extract_text(&block).as_deref(), Some("世界!\nsecond"));

    // Double-click word bounds & pixel hit-testing.
    assert_eq!(word_bounds_in_str("error: foo_bar.rs:12", 10), (7, 17));
    let geom = BlockLineGeometry {
        origin_x: 100.0,
        char_x: vec![0.0, 8.0, 16.0, 32.0],
    };
    assert_eq!(geom.hit_test_char(95.0), 0);
    assert_eq!(geom.hit_test_char(107.0), 1);
    assert_eq!(geom.hit_test_char(128.0), 3);
}

#[test]
fn agently_p0_p1_block_tools_freshness_compaction_prompt_hygiene_and_traces() {
    let pane_id = PaneId::new();
    let ws_id = WorkspaceId::new();
    let tab_id = TabId::new();

    // P0-1: Builtin tools expose list_blocks, stop_process, restart_block.
    let defs = builtin_tool_definitions();
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|v| v.pointer("/function/name").and_then(|s| s.as_str()))
        .collect();
    assert!(names.contains(&"list_blocks"));
    assert!(names.contains(&"stop_process"));
    assert!(names.contains(&"restart_block"));

    // P0-1: format_panes_list & format_blocks_list expose active process PID/ports/memory & block detail.
    let active_summary = CommandBlockSummary {
        id: BlockId(5),
        pane_id,
        command: "npm run dev".to_string(),
        cwd: Some("E:\\repo".to_string()),
        git_branch: Some("main".to_string()),
        state: BlockState::Running,
        started_at_ms: 1000,
        finished_at_ms: None,
        total_lines: 0,
        truncated_head_lines: 0,
        alt_screen_used: false,
        process: Some(ProcessTelemetry {
            pid: 7788,
            name: "node.exe".to_string(),
            memory_bytes: 120 * 1024 * 1024,
            listening_ports: vec![3000],
            child_count: 1,
        }),
    };
    let pane = PaneInfo {
        id: pane_id,
        tab_id,
        workspace_id: ws_id,
        title: "pwsh".to_string(),
        cwd: Some("E:\\repo".to_string()),
        shell: ShellProfile::default_windows(),
        lifecycle: PaneLifecycle::Running,
        agent_status: AgentStatus::Running,
        status_message: None,
        unread: false,
        cols: 120,
        rows: 36,
        active_block: Some(active_summary.clone()),
    };
    let panes_text = format_panes_list(std::slice::from_ref(&pane), Some(pane_id));
    assert!(panes_text.contains("node.exe PID:7788"));
    assert!(panes_text.contains(":3000"));

    let completed = make_completed_block(pane_id, 4, "cargo check", "error[E0425]: missing foo");
    let list_text = format_blocks_list(pane_id, std::slice::from_ref(&completed), Some(&active_summary), None, 10);
    assert!(list_text.contains("npm run dev"));
    assert!(list_text.contains("Block #4"));
    let detail_text = format_blocks_list(pane_id, &[completed], Some(&active_summary), Some(4), 10);
    assert!(detail_text.contains("error[E0425]: missing foo"));

    // P0-2: Fail-closed approval freshness validation catches CWD drift & replaced process.
    let stop_target = ApprovalTarget::ProcessControl {
        pane_id,
        pane_label: "#1".to_string(),
        action_label: "停止进程".to_string(),
        command_preview: "npm run dev".to_string(),
        force: false,
        block_id: None,
        is_restart: false,
        snapshot: PaneApprovalSnapshot {
            pane_id,
            expected_cwd: Some("E:\\repo".to_string()),
            expected_active_block_id: Some(BlockId(5)),
            require_idle: false,
        },
        risk: RiskLevel::Caution,
    };
    assert!(validate_approval_freshness(&stop_target, std::slice::from_ref(&pane), &HashMap::new(), &HashSet::new()).is_ok());

    let mut replaced_pane = pane.clone();
    replaced_pane.active_block = None;
    let err = validate_approval_freshness(&stop_target, &[replaced_pane], &HashMap::new(), &HashSet::new())
        .unwrap_err();
    assert!(err.contains("审批失效"));

    let run_target = ApprovalTarget::RunCommand {
        pane_id,
        pane_label: "#1".to_string(),
        command: "cargo test".to_string(),
        wait_mode: CommandWaitMode::Completion,
        risk: RiskLevel::Caution,
        snapshot: Some(PaneApprovalSnapshot {
            pane_id,
            expected_cwd: Some("E:\\repo".to_string()),
            expected_active_block_id: None,
            require_idle: false,
        }),
    };
    let mut drifted_pane = pane.clone();
    drifted_pane.cwd = Some("E:\\other-repo".to_string());
    let cwd_err = validate_approval_freshness(&run_target, &[drifted_pane], &HashMap::new(), &HashSet::new())
        .unwrap_err();
    assert!(cwd_err.contains("工作目录已从"));

    // P1-2: Structured compaction keeps high-signal error/port lines below line 1.
    let mut msgs = vec![
        ChatMessage::user("帮我排查构建失败"),
        ChatMessage::tool(
            "c1",
            "run_command",
            "Running cargo build...\nCompiling foo\nerror[E0308]: mismatched types in src/main.rs\nListening on port 3000",
        ),
        ChatMessage::user("继续排查"),
        ChatMessage::user("再看下日志"),
        ChatMessage::user("最新消息"),
    ];
    let rep = compact_conversation_messages(&mut msgs, 3, 100, 2).expect("must compact");
    assert!(rep.compacted_messages >= 1);
    assert!(msgs[0].content.contains("error[E0308]"));
    assert!(msgs[0].content.contains("port 3000"));

    // P1-3: System prompt is slimmed (no permanent .git/index.lock boilerplate) & exposes block tools.
    let sys_prompt = build_agent_system_prompt("PowerShell", Some("E:\\repo"), "#1234");
    assert!(sys_prompt.contains("list_blocks"));
    assert!(sys_prompt.contains("stop_process"));
    assert!(!sys_prompt.contains(".git/index.lock"));

    // P1-3: Session run trace records TTFT and total duration.
    let mut sess = WorkspaceAgentSession::default();
    sess.begin_trace(1, 1000);
    sess.note_ttft(1250);
    sess.finish_trace(2500, "completed");
    assert_eq!(sess.recent_traces.len(), 1);
    assert_eq!(sess.recent_traces[0].ttft_ms, Some(250));
    assert_eq!(sess.recent_traces[0].total_ms, Some(1500));
}

fn make_screen(
    lines: &[&str],
    cursor_row: u16,
    active_start_row: Option<u16>,
) -> wmux_protocol::model::TerminalScreen {
    use wmux_protocol::model::{CursorSnapshot, TerminalCell, TerminalScreen};
    let cell = |ch: char| TerminalCell {
        ch,
        fg: Rgb::new(226, 232, 240),
        bg: Rgb::new(15, 18, 25),
        flags: CellFlags::default(),
    };
    let rows_data: Vec<Vec<TerminalCell>> = lines
        .iter()
        .map(|text| {
            let mut row: Vec<TerminalCell> = text.chars().map(cell).collect();
            row.resize(80, cell(' '));
            row
        })
        .collect();
    TerminalScreen {
        pane_id: PaneId::new(),
        cols: 80,
        rows: rows_data.len() as u16,
        seq: 1,
        display_offset: 0,
        history_size: 0,
        cursor: CursorSnapshot {
            row: cursor_row,
            col: 4,
            visible: true,
        },
        title: String::new(),
        bracketed_paste: false,
        alt_screen: false,
        active_start_row,
        rows_data,
    }
}

fn make_block_with_lines(pane_id: PaneId, id: u64, cmd: &str, lines: &[&str]) -> CommandBlock {
    CommandBlock {
        summary: CommandBlockSummary {
            id: BlockId(id),
            pane_id,
            command: cmd.to_string(),
            cwd: Some("E:\\repo".to_string()),
            git_branch: Some("main".to_string()),
            state: BlockState::Completed { exit_code: Some(0) },
            started_at_ms: 1000,
            finished_at_ms: Some(2500),
            total_lines: lines.len(),
            truncated_head_lines: 0,
            alt_screen_used: false,
            process: None,
        },
        lines: lines
            .iter()
            .map(|text| BlockLine {
                spans: vec![BlockSpan {
                    text: (*text).to_string(),
                    fg: Rgb::new(226, 232, 240),
                    bg: Rgb::new(15, 18, 25),
                    flags: CellFlags::default(),
                }],
            })
            .collect(),
    }
}

#[test]
fn running_block_live_slice_tail_follows_newest_output_and_cursor() {
    // 36 lines of streaming output ending with an interactive y/N prompt at row 35.
    let owned: Vec<String> = (0..35)
        .map(|i| format!("build step {i:02} ok"))
        .chain(std::iter::once("Proceed with install? [y/N] ".to_string()))
        .collect();
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    let scr = make_screen(&refs, 35, Some(2));

    let (start_row, vis_rows) = compute_live_slice(Some(&scr), true);
    assert_eq!(vis_rows, 24);
    assert_eq!(start_row, 12, "window must shift forward to tail-follow row 35");
    assert!(
        start_row <= 35 && 35 < start_row + vis_rows,
        "cursor row 35 and y/N prompt must remain inside visible slice [{start_row}..{})",
        start_row + vis_rows
    );

    // Short running output (< 24 rows) remains anchored at active_start_row with min 4 rows.
    let short = make_screen(&["old", "PS> npm test", "running 1", "running 2"], 3, Some(1));
    assert_eq!(compute_live_slice(Some(&short), true), (1, 4));
}

#[test]
fn idle_prompt_fallback_preserves_multiline_prompts_without_leaking_old_output() {
    // Oh-My-Posh boxed 2-line prompt without OSC 133;A.
    let omp = make_screen(
        &[
            "old output line 1",
            "╭─ user@pc ~/repo  main",
            "╰─❯ ",
        ],
        2,
        None,
    );
    assert_eq!(compute_live_slice(Some(&omp), false), (1, 2));

    // Starship 2-line prompt separated from previous output by a blank line.
    let starship = make_screen(
        &[
            "Finished dev profile",
            "",
            "~/repo on  main via 🦀 v1.82.0",
            "❯ cargo check",
        ],
        3,
        None,
    );
    assert_eq!(compute_live_slice(Some(&starship), false), (2, 2));

    // Git Bash 2-line prompt without blank line above.
    let git_bash = make_screen(
        &[
            "total 16",
            "hubudong@PC MINGW64 /e/repo (main)",
            "$ ",
        ],
        2,
        None,
    );
    assert_eq!(compute_live_slice(Some(&git_bash), false), (1, 2));

    // Plain single-line PowerShell prompt must still NEVER pull previous command line.
    let ps_single = make_screen(
        &[
            "-a----  2026/7/19  15:49  226 skills-lock.json",
            "",
            "PS C:\\Users\\hubudong> D:",
            "PS D:\\> ",
        ],
        3,
        None,
    );
    assert_eq!(compute_live_slice(Some(&ps_single), false), (3, 1));
}

#[test]
fn eviction_delete_and_snapshot_prune_geometries_selection_and_caches() {
    let pane_id = PaneId::new();
    let mut ui = PaneBlockUiState::new(PaneViewMode::Blocks);

    ui.upsert_block_with_limits(make_completed_block(pane_id, 1, "cmd1", "error: one"), 2, 10_000);
    ui.upsert_block_with_limits(make_completed_block(pane_id, 2, "cmd2", "ok two"), 2, 10_000);

    // Populate line_geometries, text_selection, selecting_block, filter_cache, measured_heights for block 1 & 2.
    ui.line_geometries.borrow_mut().insert(
        (BlockId(1), 0),
        BlockLineGeometry {
            origin_x: 0.0,
            char_x: vec![0.0, 8.0],
        },
    );
    ui.line_geometries.borrow_mut().insert(
        (BlockId(2), 0),
        BlockLineGeometry {
            origin_x: 0.0,
            char_x: vec![0.0, 8.0],
        },
    );
    ui.measured_heights.borrow_mut().insert(BlockId(1), 88.0);
    ui.measured_heights.borrow_mut().insert(BlockId(2), 92.0);
    ui.toggle_errors_only(BlockId(1));
    assert_eq!(ui.filtered_match_count(&ui.blocks[0]), Some(1));
    ui.text_selection = Some(BlockTextSelection {
        block_id: BlockId(1),
        start: BlockTextPos::new(0, 0),
        end: BlockTextPos::new(0, 5),
    });
    ui.selecting_block = Some(BlockId(1));

    // Upserting block 3 with max_blocks = 2 evicts block 1 and MUST prune all its state.
    ui.upsert_block_with_limits(make_completed_block(pane_id, 3, "cmd3", "ok three"), 2, 10_000);
    assert_eq!(ui.blocks.len(), 2);
    assert_eq!(ui.blocks.as_slice().len(), 2);
    assert!(!ui.line_geometries.borrow().contains_key(&(BlockId(1), 0)));
    assert!(ui.line_geometries.borrow().contains_key(&(BlockId(2), 0)));
    assert!(!ui.measured_heights.borrow().contains_key(&BlockId(1)));
    assert!(!ui.filter_cache.borrow().contains_key(&BlockId(1)));
    assert!(ui.text_selection.is_none());
    assert!(ui.selecting_block.is_none());

    // Delete block 2 prunes its geometries and heights too.
    ui.delete_block(BlockId(2));
    assert!(!ui.line_geometries.borrow().contains_key(&(BlockId(2), 0)));
    assert!(!ui.measured_heights.borrow().contains_key(&BlockId(2)));

    // Snapshot replacement prunes geometries for blocks not in the new snapshot.
    ui.line_geometries.borrow_mut().insert(
        (BlockId(3), 0),
        BlockLineGeometry {
            origin_x: 0.0,
            char_x: vec![0.0, 8.0],
        },
    );
    ui.set_snapshot(vec![make_completed_block(pane_id, 9, "fresh", "ok")], None);
    assert!(!ui.line_geometries.borrow().contains_key(&(BlockId(3), 0)));
    assert_eq!(ui.blocks.as_slice().len(), 1);
    assert_eq!(ui.blocks[0].summary.id, BlockId(9));

    // Line-budget retention (`max_lines_per_pane`) evicts oldest blocks via VecDeque pop_front.
    let big_lines: Vec<&str> = vec!["line"; 80];
    ui.upsert_block_with_limits(make_block_with_lines(pane_id, 10, "big1", &big_lines), 50, 120);
    ui.upsert_block_with_limits(make_block_with_lines(pane_id, 11, "big2", &big_lines), 50, 120);
    assert_eq!(ui.blocks.len(), 1);
    assert_eq!(ui.blocks[0].summary.id, BlockId(11));
}

#[test]
fn keyboard_block_selection_sets_scroll_target_and_scrolls_into_view() {
    let pane_id = PaneId::new();
    let mut ui = PaneBlockUiState::new(PaneViewMode::Blocks);
    ui.upsert_block(make_completed_block(pane_id, 1, "c1", "o1"), 10);
    ui.upsert_block(make_completed_block(pane_id, 2, "c2", "o2"), 10);
    ui.upsert_block(make_completed_block(pane_id, 3, "c3", "o3"), 10);

    assert_eq!(ui.select_prev(), Some(BlockId(3)));
    assert_eq!(ui.pending_scroll_to_block.get(), Some(BlockId(3)));
    assert!(!ui.pinned_to_bottom);

    assert_eq!(ui.select_prev(), Some(BlockId(2)));
    assert_eq!(ui.pending_scroll_to_block.get(), Some(BlockId(2)));

    assert_eq!(ui.select_next(), Some(BlockId(3)));
    assert_eq!(ui.pending_scroll_to_block.get(), Some(BlockId(3)));

    // Stepping past last block returns to bottom prompt and clears pending target.
    assert_eq!(ui.select_next(), None);
    assert_eq!(ui.pending_scroll_to_block.get(), None);
    assert!(ui.pinned_to_bottom);

    // Pure scroll-into-view math:
    // 1. Item above viewport -> scrolls up to item_top - 12.
    assert_eq!(compute_scroll_into_view_y(600.0, 400.0, 120.0, 80.0, 2000.0), 108.0);
    // 2. Item below viewport -> scrolls down to show item bottom + 12 margin.
    assert_eq!(compute_scroll_into_view_y(100.0, 400.0, 700.0, 80.0, 2000.0), 392.0);
    // 3. Item already comfortably inside viewport -> unchanged.
    assert_eq!(compute_scroll_into_view_y(100.0, 400.0, 200.0, 80.0, 2000.0), 100.0);
    // 4. Item taller than viewport -> aligns top header cleanly near top.
    assert_eq!(compute_scroll_into_view_y(100.0, 400.0, 700.0, 900.0, 2000.0), 688.0);
}

#[test]
fn virtualized_range_renders_only_visible_window_with_exact_spacers() {
    // 100 blocks of height 100px each, gap 8px, starting at top = 8.0.
    let gap = 8.0f32;
    let mut slots = Vec::new();
    let mut y = 8.0f32;
    for i in 0..100 {
        slots.push(BlockSlot {
            index: i,
            block_id: BlockId(i as u64 + 1),
            top: y,
            height: 100.0,
        });
        y += 100.0 + gap;
    }

    // Viewport at scroll_y = 5400, height = 500, overscan = 200 -> window [5200..6100].
    let (range, top_sp, bot_sp) = compute_virtualized_range(&slots, 5400.0, 500.0, 200.0, gap);
    assert!(range.len() < 15, "only blocks near viewport should render, got {:?}", range);
    assert!(range.start > 40 && range.end < 70);

    // Exact alignment check: `8.0 + top_sp + gap == slots[range.start].top`
    let rendered_first_top = 8.0 + top_sp + gap;
    assert!(
        (rendered_first_top - slots[range.start].top).abs() < 1e-3,
        "top spacer must place first visible card at exact unvirtualized y ({rendered_first_top} vs {})",
        slots[range.start].top
    );
    // Total virtualized span equals unvirtualized span:
    let visible_span =
        (slots[range.end - 1].top + slots[range.end - 1].height) - slots[range.start].top;
    let total_virt = top_sp + gap + visible_span + gap + bot_sp;
    let total_raw = (slots[99].top + slots[99].height) - slots[0].top;
    assert!(
        (total_virt - total_raw).abs() < 1e-3,
        "virtualized total height ({total_virt}) must match unvirtualized height ({total_raw})"
    );
}

#[test]
fn filtered_and_expanded_height_estimates_match_render_caps_and_cache() {
    let pane_id = PaneId::new();
    let mut ui = PaneBlockUiState::new(PaneViewMode::Blocks);

    // 1,200 error lines — exceeds both MAX_FILTERED_RENDER_LINES (400) and MAX_EXPANDED_RENDER_LINES (800).
    let lines: Vec<&str> = vec!["error: something failed"; 1200];
    let block = make_block_with_lines(pane_id, 77, "cargo check", &lines);
    assert!(line_matches_filter(&block.lines[0], "failed", true));
    assert!(!line_matches_filter(&block.lines[0], "other", true));

    // Filtered mode: 1,200 matches capped to 400 rendered lines + 1 truncation banner = 401.
    ui.toggle_errors_only(BlockId(77));
    assert_eq!(ui.filtered_match_count(&block), Some(1200));
    assert_eq!(
        count_rendered_lines(&block, &ui, 200),
        MAX_FILTERED_RENDER_LINES + 1
    );
    let filtered_h = estimate_completed_block_height(&block, &ui, 200, 19.0);
    assert!(
        filtered_h < 10_000.0,
        "filtered height must reflect 400-line render cap, got {filtered_h}"
    );
    // Cache is populated and invalidates when query changes.
    assert!(ui.filter_cache.borrow().contains_key(&BlockId(77)));
    ui.push_filter_query(BlockId(77), "nonexistent");
    assert_eq!(ui.filtered_match_count(&block), Some(0));
    assert_eq!(count_rendered_lines(&block, &ui, 200), 1);

    // Unfiltered expanded mode: 1,200 lines capped to 800 + 1 banner + 1 recollapse button = 802.
    ui.clear_filter(BlockId(77));
    ui.toggle_expanded_long(BlockId(77));
    assert_eq!(
        count_rendered_lines(&block, &ui, 200),
        MAX_EXPANDED_RENDER_LINES + 2
    );
}
