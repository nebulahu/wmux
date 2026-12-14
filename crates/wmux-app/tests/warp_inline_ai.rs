use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;
use wmux_app::ai::build_agent_system_prompt_for_mode;
use wmux_app::ai_tools::{
    is_readonly_tool_name, search_mcp_tools_definition, search_symbols_tool_definition,
};
use wmux_app::config::{AiAgentMode, AiConfig, AiModelProfile, AiModelRole, AiProtocol, AppConfig};
use wmux_app::mcp_client::{
    MCP_DYNAMIC_DISCOVERY_THRESHOLD, McpToolSpec, search_mcp_tool_specs,
};
use wmux_app::project_rules::{
    expand_workflow_command, load_project_rules, load_project_workflows,
};
use wmux_app::repo_index::{RepoIndex, format_symbol_search_results};
use wmux_app::ui::ai_session::{
    AgentDisplayItem, AgentSessionTarget, AiAssistantController, ContextAttachment,
    PendingAgentAction, WorkspaceAgentSession,
};
use wmux_app::ui::block_state::{
    BlockQueue, PaneBlockUiState, TimelineEntry, build_merged_timeline,
};
use wmux_app::ui::mission_control::{
    MissionControlFilter, collect_mission_control_entries_with_inline,
    count_attention_panes_with_inline,
};
use wmux_app::ui::warp_input::{
    ResolvedInputKind, WarpInputAction, WarpInputMode, WarpInputState,
    classify_universal_input_kind,
};
use wmux_protocol::ipc::DaemonStateSnapshot;
use wmux_protocol::model::{
    AgentStatus, BlockId, BlockState, CommandBlock, CommandBlockSummary, PaneId, PaneInfo,
    PaneLifecycle, PaneViewMode, ShellProfile, TabId, WorkspaceId, WorkspaceInfo,
};

fn make_completed_block(pane_id: PaneId, id: u64, cmd: &str, exit_code: i32) -> CommandBlock {
    CommandBlock {
        summary: CommandBlockSummary {
            id: BlockId(id),
            pane_id,
            command: cmd.to_string(),
            cwd: Some("E:\\repo".to_string()),
            git_branch: Some("main".to_string()),
            state: BlockState::Completed {
                exit_code: Some(exit_code),
            },
            started_at_ms: id * 1000,
            finished_at_ms: Some(id * 1000 + 250),
            total_lines: 1,
            truncated_head_lines: 0,
            alt_screen_used: false,
            process: None,
        },
        lines: Vec::new(),
    }
}

#[test]
fn m1_merged_timeline_interleaves_terminal_blocks_inline_turns_continuations_and_evictions() {
    let pane_id = PaneId::new();
    let mut blocks = BlockQueue::new();
    blocks.push_back(make_completed_block(pane_id, 2, "cargo check", 1));
    blocks.push_back(make_completed_block(pane_id, 3, "cargo test", 0));

    let mut sess = WorkspaceAgentSession::default();
    // Turn 1 happened before any terminal block
    let t1 = sess.begin_inline_turn(None, 100, Vec::new(), Some("诊断".to_string()));
    sess.display_items.push(AgentDisplayItem::UserBubble {
        prompt: "先看下仓库".to_string(),
        attached_screen: false,
    });
    // Turn 2 anchored to an already-evicted block #1
    let t2 = sess.begin_inline_turn(Some(BlockId(1)), 200, Vec::new(), Some("执行".to_string()));
    sess.display_items.push(AgentDisplayItem::UserBubble {
        prompt: "修复编译错误".to_string(),
        attached_screen: false,
    });
    // Turn 3 anchored right after block #2, then split after AI ran block #3
    let t3 = sess.begin_inline_turn(Some(BlockId(2)), 300, Vec::new(), Some("执行".to_string()));
    sess.display_items.push(AgentDisplayItem::UserBubble {
        prompt: "帮我跑测试".to_string(),
        attached_screen: false,
    });
    sess.split_inline_turn_after_command(BlockId(3), 400);
    let t4 = sess.inline_turns.last().unwrap().turn_id;
    assert!(sess.inline_turns.last().unwrap().is_continuation);
    sess.display_items.push(AgentDisplayItem::AssistantBubble {
        id: 1,
        reasoning: String::new(),
        reasoning_expanded: false,
        content: "测试全部通过！".to_string(),
        streaming: false,
    });

    let merged = build_merged_timeline(&blocks, &sess.inline_turns);
    assert_eq!(
        merged,
        vec![
            TimelineEntry::AgentTurn { turn_idx: 0, turn_id: t1 },
            TimelineEntry::AgentTurn { turn_idx: 1, turn_id: t2 },
            TimelineEntry::Terminal { block_idx: 0, block_id: BlockId(2) },
            TimelineEntry::AgentTurn { turn_idx: 2, turn_id: t3 },
            TimelineEntry::Terminal { block_idx: 1, block_id: BlockId(3) },
            TimelineEntry::AgentTurn { turn_idx: 3, turn_id: t4 },
        ]
    );
    assert_eq!(sess.turn_display_slice(&sess.inline_turns[2]).len(), 1);
    assert_eq!(sess.turn_display_slice(&sess.inline_turns[3]).len(), 1);
}

#[test]
fn m1_parallel_pane_sessions_isolate_state_and_surface_in_mission_control() {
    let ws_id = WorkspaceId::new();
    let tab_id = TabId::new();
    let p1 = PaneId::new();
    let p2 = PaneId::new();
    let mut ai = AiAssistantController::default();

    let t1 = AgentSessionTarget::Pane { ws_id, pane_id: p1 };
    let t2 = AgentSessionTarget::Pane { ws_id, pane_id: p2 };
    ai.session_for_target_mut(t1).pending_action = Some(PendingAgentAction::PlanApproval {
        plan_markdown: "## 计划\n1. 修改 auth.rs".to_string(),
    });
    ai.session_for_target_mut(t2)
        .begin_inline_turn(None, 500, Vec::new(), Some("执行".to_string()));

    // Sessions for p1 and p2 are completely independent.
    assert!(ai.pane_session(p1).unwrap().pending_action.is_some());
    assert!(ai.pane_session(p2).unwrap().pending_action.is_none());

    let make_pane = |id: PaneId, title: &str| PaneInfo {
        id,
        workspace_id: ws_id,
        tab_id,
        title: title.to_string(),
        cwd: Some("E:\\repo".to_string()),
        shell: ShellProfile::default_windows(),
        cols: 120,
        rows: 30,
        lifecycle: PaneLifecycle::Running,
        agent_status: AgentStatus::Idle,
        status_message: None,
        unread: false,
        active_block: None,
    };
    let state = DaemonStateSnapshot {
        top_tabs: Vec::new(),
        active_top_tab: None,
        workspaces: vec![WorkspaceInfo {
            id: ws_id,
            name: "main-ws".to_string(),
            cwd: Some("E:\\repo".to_string()),
            git: None,
            agent_status: AgentStatus::Idle,
            status_message: None,
            unread_count: 0,
            dormant: false,
            tabs: Vec::new(),
            active_tab: tab_id,
        }],
        active_workspace: Some(ws_id),
        panes: vec![make_pane(p1, "backend"), make_pane(p2, "frontend")],
    };

    assert_eq!(
        count_attention_panes_with_inline(&state, &ai.sessions, &ai.pane_sessions),
        1
    );
    let entries = collect_mission_control_entries_with_inline(
        &state,
        &HashMap::new(),
        &ai.sessions,
        &ai.pane_sessions,
        &HashMap::new(),
        Instant::now(),
        MissionControlFilter::Attention,
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].pane_id, p1);
    assert!(entries[0].pending_ai_approval);
}

#[test]
fn m2_universal_input_classifier_modes_attachments_and_slash_mentions() {
    // Terminal-first Auto mode never hijacks CLI commands, custom binaries, paths, or typos like `E"`.
    assert_eq!(
        classify_universal_input_kind("cargo test --workspace", WarpInputMode::Auto, false),
        ResolvedInputKind::Shell
    );
    assert_eq!(
        classify_universal_input_kind("E\"", WarpInputMode::Auto, false),
        ResolvedInputKind::Shell
    );
    assert_eq!(
        classify_universal_input_kind("pytest", WarpInputMode::Auto, false),
        ResolvedInputKind::Shell
    );

    // `# <intent>` routes to NL2Cmd.
    assert_eq!(
        classify_universal_input_kind("# 找出占用 8080 端口的进程", WarpInputMode::Auto, false),
        ResolvedInputKind::Nl2Cmd
    );

    // Chinese natural language, `?`, `/plan`, multi-word English, and attached context route to Agent.
    assert_eq!(
        classify_universal_input_kind("帮我分析为什么编译失败", WarpInputMode::Auto, false),
        ResolvedInputKind::Agent
    );
    assert_eq!(
        classify_universal_input_kind("/plan 重构认证模块", WarpInputMode::Auto, false),
        ResolvedInputKind::Agent
    );
    assert_eq!(
        classify_universal_input_kind("explain why the build failed", WarpInputMode::Auto, false),
        ResolvedInputKind::Agent
    );
    assert_eq!(
        classify_universal_input_kind("cargo test", WarpInputMode::Auto, true),
        ResolvedInputKind::Agent
    );
    assert_eq!(
        classify_universal_input_kind("帮我解释一下", WarpInputMode::Shell, true),
        ResolvedInputKind::Shell
    );

    // Ctrl+I toggles Agent mode; Shift+Tab cycles modes; Backspace pops attachment when empty.
    let mut ed = WarpInputState::new();
    assert_eq!(ed.mode, WarpInputMode::Auto);
    assert_eq!(
        ed.handle_key("i", true, false, false, None, "pwsh"),
        WarpInputAction::Consumed
    );
    assert_eq!(ed.mode, WarpInputMode::Agent);

    ed.add_attachment(ContextAttachment::GitDiff { staged: false });
    assert_eq!(ed.attachments.len(), 1);
    assert_eq!(
        ed.handle_key("backspace", false, false, false, None, "pwsh"),
        WarpInputAction::Consumed
    );
    assert!(ed.attachments.is_empty());

    ed.set_text("看看 @main");
    assert_eq!(ed.active_at_mention().map(|(_, q)| q), Some("main".to_string()));

    ed.set_text("/pl");
    assert_eq!(ed.active_slash_command().map(|(_, q)| q), Some("pl".to_string()));
}

#[test]
fn m3_plan_mode_tiered_model_routing_project_rules_and_workflows() {
    let cfg = AiConfig {
        agent_mode: AiAgentMode::Plan,
        max_execute_steps: Some(24),
        fast_profile: Some("fast".to_string()),
        plan_profile: Some("planner".to_string()),
        execute_profile: Some("coder".to_string()),
        profiles: vec![
            AiModelProfile {
                name: "fast".to_string(),
                protocol: AiProtocol::OpenAiCompatible,
                base_url: "https://api.example.com/v1".to_string(),
                model: "qwen-turbo".to_string(),
                api_key: "sk-fast-123456".to_string(),
            },
            AiModelProfile {
                name: "planner".to_string(),
                protocol: AiProtocol::AnthropicMessages,
                base_url: "https://api.anthropic.com".to_string(),
                model: "claude-opus-4".to_string(),
                api_key: "sk-plan-123456".to_string(),
            },
            AiModelProfile {
                name: "coder".to_string(),
                protocol: AiProtocol::AnthropicMessages,
                base_url: "https://api.anthropic.com".to_string(),
                model: "claude-sonnet-4".to_string(),
                api_key: "sk-code-123456".to_string(),
            },
        ],
        ..AiConfig::default()
    };

    assert_eq!(cfg.effective_config_for_role(AiModelRole::Fast).model, "qwen-turbo");
    assert_eq!(cfg.effective_config_for_role(AiModelRole::Plan).model, "claude-opus-4");
    assert_eq!(cfg.effective_config_for_role(AiModelRole::Execute).model, "claude-sonnet-4");
    assert_eq!(cfg.effective_max_execute_steps(), 24);

    let plan_prompt = build_agent_system_prompt_for_mode(AiAgentMode::Plan, "PowerShell", Some("E:\\repo"), "#1");
    assert!(plan_prompt.contains("规划 / 方案"));

    // Config TOML persistence round-trip preserves tiered routing fields and Plan mode.
    let tmp = std::env::temp_dir().join(format!("wmux-m3-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join(".wmux").join("rules")).unwrap();
    let cfg_path = tmp.join("config.toml");
    AppConfig::save_ai_config_at(&cfg_path, &cfg).unwrap();
    let reloaded = AppConfig::from_toml(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(reloaded.ai.agent_mode, AiAgentMode::Plan);
    assert_eq!(reloaded.ai.fast_profile.as_deref(), Some("fast"));
    assert_eq!(reloaded.ai.plan_profile.as_deref(), Some("planner"));
    assert_eq!(reloaded.ai.execute_profile.as_deref(), Some("coder"));
    assert_eq!(reloaded.ai.max_execute_steps, Some(24));

    // Project rules & workflows discovery.
    fs::write(tmp.join("AGENTS.md"), "Always run cargo test before commit.").unwrap();
    fs::write(tmp.join(".wmux").join("rules").join("style.md"), "Use snake_case.").unwrap();
    fs::write(
        tmp.join(".wmux.toml"),
        r#"
[[workflows]]
name = "check"
description = "Run workspace checks"
command = "cargo test -p {{args}}"
"#,
    )
    .unwrap();

    let rules = load_project_rules(&tmp);
    assert_eq!(rules.sources.len(), 2);
    assert!(rules.combined_prompt.contains("Always run cargo test"));
    assert!(rules.combined_prompt.contains("Use snake_case"));

    let workflows = load_project_workflows(&tmp);
    assert_eq!(workflows.len(), 1);
    assert_eq!(workflows[0].name, "check");
    assert_eq!(
        expand_workflow_command(&workflows[0].command, "wmux-app"),
        "cargo test -p wmux-app"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn m4_local_history_ghost_text_prefix_and_arrow_right_acceptance() {
    let mut ed = WarpInputState::new();
    ed.push_history("cargo test -p wmux-app --test warp_blocks".to_string());
    ed.set_text("cargo test -p");
    ed.refresh_local_history_ghost();

    assert_eq!(ed.ghost_suffix(), Some(" wmux-app --test warp_blocks"));
    assert_eq!(
        ed.handle_key("right", false, false, false, None, "pwsh"),
        WarpInputAction::Consumed
    );
    assert_eq!(ed.text(), "cargo test -p wmux-app --test warp_blocks");
    assert!(ed.ghost_suffix().is_none());
}

#[test]
fn m5_repo_index_symbols_and_mcp_dynamic_tool_discovery() {
    let tmp = std::env::temp_dir().join(format!("wmux-m5-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("src")).unwrap();
    fs::write(
        tmp.join("src").join("auth.rs"),
        "pub struct AuthSession {}\npub async fn verify_jwt_token(raw: &str) -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        tmp.join("src").join("client.ts"),
        "export interface ApiClient {}\nexport async function fetchUserProfile() {}\n",
    )
    .unwrap();

    let idx = RepoIndex::build(&tmp);
    assert_eq!(idx.files.len(), 2);
    let file_hits = idx.search_files("auth", 5);
    assert_eq!(file_hits.first().map(|(r, _)| *r), Some("src/auth.rs"));

    let sym_hits = idx.search_symbols("verify_jwt", 5);
    assert_eq!(sym_hits.len(), 1);
    assert_eq!(sym_hits[0].name, "verify_jwt_token");
    assert_eq!(sym_hits[0].kind, "fn");
    assert_eq!(sym_hits[0].line, 2);

    let ts_hits = idx.search_symbols("ApiClient", 5);
    assert_eq!(ts_hits.len(), 1);
    assert_eq!(ts_hits[0].kind, "interface");

    let formatted = format_symbol_search_results(&tmp, "AuthSession", 5);
    assert!(formatted.contains("AuthSession"));
    assert!(formatted.contains("src/auth.rs:1"));

    // Both new tools are read-only and expose valid schemas.
    assert!(is_readonly_tool_name("search_symbols"));
    assert!(is_readonly_tool_name("search_mcp_tools"));
    assert_eq!(
        search_symbols_tool_definition()["function"]["name"].as_str(),
        Some("search_symbols")
    );
    assert_eq!(
        search_mcp_tools_definition()["function"]["name"].as_str(),
        Some("search_mcp_tools")
    );

    // MCP dynamic discovery ranks relevant tools out of a large (>15) tool catalog.
    let mut specs = Vec::new();
    for i in 0..(MCP_DYNAMIC_DISCOVERY_THRESHOLD + 10) {
        specs.push(McpToolSpec {
            server_name: if i == 3 { "github".into() } else { "misc".into() },
            tool_name: if i == 3 {
                "create_issue".into()
            } else {
                format!("dummy_tool_{i}")
            },
            namespaced_name: if i == 3 {
                "mcp__github__create_issue".into()
            } else {
                format!("mcp__misc__dummy_tool_{i}")
            },
            description: if i == 3 {
                "Create a GitHub issue in a repository".into()
            } else {
                "Unrelated utility".into()
            },
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
        });
    }
    let found = search_mcp_tool_specs(&specs, "github issue", 3);
    assert!(!found.is_empty());
    assert_eq!(found[0].namespaced_name, "mcp__github__create_issue");

    // Verify PaneBlockUiState layout invalidation & agent turn collapse.
    let mut ui = PaneBlockUiState::new(PaneViewMode::Blocks);
    ui.measured_agent_heights.borrow_mut().insert(1, 220.0);
    ui.toggle_collapse_agent_turn(1);
    assert!(ui.collapsed_agent_turns.contains(&1));
    assert!(!ui.measured_agent_heights.borrow().contains_key(&1));
    let _ = PathBuf::from(&tmp);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "requires live configured AI model in %APPDATA%\\wmux\\config.toml"]
fn live_warp_inline_ai_end_to_end_nl2cmd_plan_symbols_quickfix_and_mcp() {
    use std::sync::atomic::AtomicBool;
    use wmux_app::ai::{ChatMessage, stream_ai_chat};
    use wmux_app::ai_tools::{execute_read_file, execute_search_files, readonly_tool_definitions};

    let cfg = AppConfig::load_or_create_default();
    let ai_cfg = cfg.ai.effective_config();
    assert!(
        ai_cfg.is_ready(),
        "expected configured AI API key in %APPDATA%\\wmux\\config.toml"
    );
    eprintln!(
        "[live-warp-ai] protocol={} model={}",
        ai_cfg.protocol.label(),
        ai_cfg.model
    );
    let cancel = AtomicBool::new(false);

    // 1. Live M2 NL2Cmd (`# <intent>`)
    let nl2cmd_sys = "你是终端命令生成器。目标 Shell：PowerShell，当前目录：E:\\AiTool\\Antigravity\\Tmux。\n\
                      只输出一条可直接执行的单行 Shell 命令，不要任何 Markdown 代码块围栏、不要多余解释、不要前后缀。";
    let nl2cmd_out = stream_ai_chat(
        &ai_cfg,
        nl2cmd_sys,
        &[ChatMessage::user("列出当前目录下体积最大的前 5 个文件")],
        &[],
        &cancel,
        |_| {},
    )
    .expect("live NL2Cmd request");
    let generated_cmd = nl2cmd_out.content.trim().to_string();
    eprintln!("[live-warp-ai][M2 NL2Cmd] => {generated_cmd}");
    assert!(!generated_cmd.is_empty(), "NL2Cmd must return a non-empty command");
    assert!(
        !generated_cmd.contains("```"),
        "NL2Cmd raw reply should follow no-fence rule or strip cleanly: {generated_cmd}"
    );

    // 2. Live M3 Plan Mode + M5 `search_symbols` against this real workspace
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let mut plan_tools = readonly_tool_definitions();
    plan_tools.push(search_symbols_tool_definition());
    let plan_sys = build_agent_system_prompt_for_mode(
        AiAgentMode::Plan,
        "PowerShell",
        Some(&repo_root.to_string_lossy()),
        "pane_id=test-pane (短ID: test0001)",
    );
    let mut plan_msgs = vec![ChatMessage::user(
        "请用 search_symbols 定位本仓库中的 `build_merged_timeline` 函数，然后输出一个简洁的 3 点修改计划（不要修改文件）。",
    )];
    let mut used_search_symbols = false;
    let mut final_plan = String::new();
    for step in 0..6 {
        let step_tools = if step == 5 { &[][..] } else { &plan_tools[..] };
        let out = stream_ai_chat(&ai_cfg, &plan_sys, &plan_msgs, step_tools, &cancel, |_| {})
            .expect("live Plan Mode step");
        plan_msgs.push(ChatMessage::assistant(
            out.content.clone(),
            out.reasoning.clone(),
            out.tool_calls.clone(),
        ));
        if out.tool_calls.is_empty() {
            final_plan = out.content;
            break;
        }
        for tc in out.tool_calls {
            eprintln!("[live-warp-ai][M3/M5 Plan step {step}] tool_call: {}({})", tc.name, tc.arguments);
            assert!(
                is_readonly_tool_name(&tc.name),
                "Plan mode must never invoke mutating tool: {}",
                tc.name
            );
            let args: serde_json::Value =
                serde_json::from_str(&tc.arguments).unwrap_or_else(|_| serde_json::json!({}));
            let tool_out = match tc.name.as_str() {
                "search_symbols" => {
                    used_search_symbols = true;
                    let q = args
                        .get("query")
                        .and_then(|v| v.as_str())
                        .unwrap_or("build_merged_timeline");
                    format_symbol_search_results(&repo_root, q, 10)
                }
                "read_file" => {
                    let p = args
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("crates/wmux-app/src/ui/block_state.rs");
                    let sl = args
                        .get("start_line")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize);
                    let el = args
                        .get("end_line")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize);
                    execute_read_file(&repo_root.join(p), sl, el)
                }
                "search_files" => {
                    let p = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
                    let pat = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
                    execute_search_files(&repo_root.join(p), pat)
                }
                _ => "ok".to_string(),
            };
            plan_msgs.push(ChatMessage::tool(tc.id, tc.name, tool_out));
        }
    }
    eprintln!("[live-warp-ai][M3 Plan output] =>\n{final_plan}");
    assert!(used_search_symbols, "expected model to call search_symbols");
    assert!(
        final_plan.contains("block_state") || final_plan.contains("build_merged_timeline"),
        "expected plan to reference located symbol/file, got: {final_plan}"
    );

    // 3. Live M4 Active AI: Failed-Block Quick Fix & Ghost Text Next-Command Prediction
    let quickfix_sys = "你是终端报错速修专家（Shell：PowerShell）。只输出一条最直接的单行修复命令，无 Markdown、无解释；若无法靠单条命令修复则输出空行。";
    let qf_out = stream_ai_chat(
        &ai_cfg,
        quickfix_sys,
        &[ChatMessage::user(
            "失败命令：`git comit -m \"fix typo\"`\n错误输出：\ngit: 'comit' is not a git command. See 'git --help'.\nThe most similar command is\n\tcommit",
        )],
        &[],
        &cancel,
        |_| {},
    )
    .expect("live quickfix");
    let qf_cmd = qf_out.content.trim().to_string();
    eprintln!("[live-warp-ai][M4 QuickFix] => {qf_cmd}");
    assert!(
        qf_cmd.contains("git commit"),
        "expected quickfix to correct typo to `git commit`, got: {qf_cmd}"
    );

    let ghost_sys = "你是终端下一条命令预测器。目标 Shell：PowerShell，目录：E:\\AiTool\\Antigravity\\Tmux。\n\
                     只输出一条最可能执行的单行命令（无解释、无 Markdown）。若当前输入前缀非空，输出必须以该前缀开头。无法预测则输出空行。";
    let ghost_out = stream_ai_chat(
        &ai_cfg,
        ghost_sys,
        &[ChatMessage::user(
            "最近命令记录：\n$ git status\nmodified: src/main.rs\n\n当前输入前缀：`git `",
        )],
        &[],
        &cancel,
        |_| {},
    )
    .expect("live ghost suggestion");
    let ghost_cmd = ghost_out.content.trim().to_string();
    eprintln!("[live-warp-ai][M4 GhostText] => {ghost_cmd}");
    assert!(
        ghost_cmd.starts_with("git ") && ghost_cmd.len() > 4,
        "expected ghost prediction starting with `git `, got: {ghost_cmd}"
    );

    // 4. Live M5 MCP Dynamic Tool Discovery (> 15 tools hidden behind `search_mcp_tools`)
    let mut specs = Vec::new();
    for i in 0..(MCP_DYNAMIC_DISCOVERY_THRESHOLD + 8) {
        specs.push(McpToolSpec {
            server_name: if i == 5 { "github".into() } else { "util".into() },
            tool_name: if i == 5 {
                "create_issue".into()
            } else {
                format!("helper_{i}")
            },
            namespaced_name: if i == 5 {
                "mcp__github__create_issue".into()
            } else {
                format!("mcp__util__helper_{i}")
            },
            description: if i == 5 {
                "Create a new issue in a GitHub repository".into()
            } else {
                "Internal helper".into()
            },
            input_schema: serde_json::json!({"type": "object", "properties": {"title": {"type": "string"}}}),
        });
    }
    let mcp_tools = vec![search_mcp_tools_definition()];
    let mcp_out = stream_ai_chat(
        &ai_cfg,
        "你需要先使用 search_mcp_tools 工具检索外部 MCP 工具，再告诉用户找到的工具名。",
        &[ChatMessage::user("请查找用于创建 GitHub Issue 的 MCP 工具")],
        &mcp_tools,
        &cancel,
        |_| {},
    )
    .expect("live MCP dynamic discovery");
    eprintln!("[live-warp-ai][M5 MCP] tool_calls={:?}", mcp_out.tool_calls);
    assert!(
        mcp_out.tool_calls.iter().any(|tc| tc.name == "search_mcp_tools"),
        "expected model to invoke search_mcp_tools meta-tool"
    );
    let q_arg = serde_json::from_str::<serde_json::Value>(&mcp_out.tool_calls[0].arguments)
        .ok()
        .and_then(|v| v.get("query").and_then(|s| s.as_str()).map(str::to_string))
        .unwrap_or_else(|| "github issue".to_string());
    let matched = search_mcp_tool_specs(&specs, &q_arg, 5);
    eprintln!(
        "[live-warp-ai][M5 MCP matched for query={q_arg:?}] => {:?}",
        matched.iter().map(|s| &s.namespaced_name).collect::<Vec<_>>()
    );
    assert!(
        matched.iter().any(|s| s.namespaced_name == "mcp__github__create_issue"),
        "expected search_mcp_tool_specs to surface mcp__github__create_issue"
    );
}

