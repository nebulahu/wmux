use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use tempfile::TempDir;
use wmux_app::ai::{
    AiStreamEvent, ChatMessage, ChatRole, InputRoute, MarkdownSegment, RiskLevel, SseStreamParser,
    ToolCall, assess_command_risk, classify_agent_input, classify_shell_command_risk,
    detect_terminal_error, parse_chat_completions_endpoint, prune_conversation_messages,
    redact_secret, split_markdown_segments, stream_ai_chat, truncate_tool_output,
};
use wmux_app::ai_tools::{
    PathAccess, builtin_tool_definitions, check_read_path_access, detect_pane_busy_reason,
    evaluate_run_command_risk, execute_list_directory, execute_read_file, execute_search_files,
};
use wmux_app::config::{AiConfig, AppAction, AppConfig, KeyStroke, KeymapRouter, Modifiers};
use wmux_app::ui::ai_panel::extract_incremental_pane_output;
use wmux_protocol::model::{
    AgentStatus, CellFlags, CursorSnapshot, PaneId, PaneInfo, PaneLifecycle, Rgb, ShellProfile,
    TabId, TerminalCell, TerminalScreen, WorkspaceId,
};

fn make_row(text: &str, cols: usize) -> Vec<TerminalCell> {
    let fg = Rgb::new(226, 232, 240);
    let bg = Rgb::new(15, 18, 25);
    let mut row: Vec<TerminalCell> = text
        .chars()
        .map(|ch| TerminalCell {
            ch,
            fg,
            bg,
            flags: CellFlags::default(),
        })
        .collect();
    while row.len() < cols {
        row.push(TerminalCell {
            ch: ' ',
            fg,
            bg,
            flags: CellFlags::default(),
        });
    }
    row
}

fn sample_pane_info(status: AgentStatus) -> PaneInfo {
    PaneInfo {
        id: PaneId::new(),
        tab_id: TabId::new(),
        workspace_id: WorkspaceId::new(),
        title: "PowerShell".to_string(),
        cwd: Some("E:\\repo".to_string()),
        shell: ShellProfile::default_windows(),
        lifecycle: PaneLifecycle::Running,
        agent_status: status,
        status_message: None,
        unread: false,
        cols: 80,
        rows: 24,
        active_block: None,
    }
}

#[test]
fn classifies_shell_commands_vs_natural_language_intents_accurately() {
    assert_eq!(
        classify_agent_input("ls -la", false),
        Some(InputRoute::DirectShellCommand("ls -la".to_string()))
    );
    assert_eq!(
        classify_agent_input("git status", false),
        Some(InputRoute::DirectShellCommand("git status".to_string()))
    );
    assert_eq!(
        classify_agent_input("cd D:\\webcode\\asus-plus", false),
        Some(InputRoute::DirectShellCommand(
            "cd D:\\webcode\\asus-plus".to_string()
        ))
    );
    assert_eq!(
        classify_agent_input("查看当前目录下的所有文件", false),
        Some(InputRoute::AiIntentQuery(
            "查看当前目录下的所有文件".to_string()
        ))
    );
    assert_eq!(
        classify_agent_input("df -h", true),
        Some(InputRoute::AiIntentQuery("df -h".to_string()))
    );
}

#[test]
fn allowlist_command_risk_classifier_guards_autonomous_execution() {
    // Pure read-only diagnostics -> Safe
    assert_eq!(classify_shell_command_risk("Get-ChildItem -Force"), RiskLevel::Safe);
    assert_eq!(classify_shell_command_risk("git status"), RiskLevel::Safe);
    assert_eq!(classify_shell_command_risk("git diff HEAD"), RiskLevel::Safe);
    assert_eq!(
        classify_shell_command_risk("netstat -ano | findstr 8080"),
        RiskLevel::Safe
    );
    assert_eq!(classify_shell_command_risk("cargo check"), RiskLevel::Safe);

    // Output redirections, package installs, branch deletion, or server startups -> Caution
    assert_eq!(
        classify_shell_command_risk("echo hello > out.txt"),
        RiskLevel::Caution
    );
    assert_eq!(
        classify_shell_command_risk("npm install axios"),
        RiskLevel::Caution
    );
    assert_eq!(
        classify_shell_command_risk("git branch -D feature/old"),
        RiskLevel::Caution
    );
    assert_eq!(
        evaluate_run_command_risk("Get-ChildItem", "startup"),
        RiskLevel::Caution
    );

    // Destructive commands -> Destructive
    assert_eq!(
        classify_shell_command_risk("rm -rf /var/tmp/build"),
        RiskLevel::Destructive
    );
    assert_eq!(
        assess_command_risk("git reset --hard HEAD~1", RiskLevel::Safe),
        RiskLevel::Destructive
    );
}

#[test]
fn detects_terminal_command_errors_and_busy_panes() {
    let screen = vec![
        make_row("root@ecs:~# lss", 60),
        make_row("Command 'lss' not found, but there are 18 similar ones.", 60),
        make_row("root@ecs:~# ", 60),
    ];
    let det = detect_terminal_error(&screen, AgentStatus::Idle).expect("should detect lss error");
    assert!(det.summary_line.contains("Command 'lss' not found"));

    // Idle PowerShell prompt is NOT busy.
    let idle_pane = sample_pane_info(AgentStatus::Idle);
    let idle_screen = TerminalScreen {
        pane_id: idle_pane.id,
        seq: 0,
        cols: 60,
        rows: 3,
        display_offset: 0,
        history_size: 0,
        cursor: CursorSnapshot {
            col: 12,
            row: 1,
            visible: true,
        },
        rows_data: vec![
            make_row("Windows PowerShell", 60),
            make_row("PS E:\\repo> ", 60),
            make_row("", 60),
        ],
        title: "PowerShell".to_string(),
        bracketed_paste: false,
        alt_screen: false,
        active_start_row: None,
    };
    assert!(detect_pane_busy_reason(&idle_pane, Some(&idle_screen), false).is_none());

    // Foreground dev server with blank cursor line below active server log IS detected as busy!
    let server_screen = TerminalScreen {
        cursor: CursorSnapshot {
            col: 0,
            row: 2,
            visible: true,
        },
        rows_data: vec![
            make_row("PS E:\\repo> npm run dev", 60),
            make_row("VITE v6.0 ready in 312 ms -> http://localhost:5173/", 60),
            make_row("", 60),
        ],
        ..idle_screen
    };
    let busy_msg = detect_pane_busy_reason(&idle_pane, Some(&server_screen), false)
        .expect("running dev server should mark pane busy");
    assert!(busy_msg.contains("VITE"));
}

#[test]
fn enforces_workspace_path_boundaries_and_sensitive_file_guards() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("project");
    let src_dir = ws_root.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(ws_root.join("node_modules").join("pkg")).unwrap();

    let main_rs = src_dir.join("main.rs");
    std::fs::write(&main_rs, "fn main() {\n    println!(\"hello wmux\");\n}\n").unwrap();
    std::fs::write(ws_root.join(".env"), "API_SECRET=super-secret-123\n").unwrap();
    std::fs::write(ws_root.join(".env.example"), "API_SECRET=\n").unwrap();

    let outside_file = tmp.path().join("outside_secret.txt");
    std::fs::write(&outside_file, "outside").unwrap();

    // 1. Inside workspace normal file & .env.example -> Allowed
    assert!(matches!(
        check_read_path_access("src/main.rs", Some(&ws_root), true),
        PathAccess::Allowed(_)
    ));
    assert!(matches!(
        check_read_path_access(".env.example", Some(&ws_root), true),
        PathAccess::Allowed(_)
    ));

    // 2. Sensitive `.env` or SSH key inside workspace -> RequiresApproval
    assert!(matches!(
        check_read_path_access(".env", Some(&ws_root), true),
        PathAccess::RequiresApproval { .. }
    ));
    assert!(matches!(
        check_read_path_access("~/.ssh/id_rsa", Some(&ws_root), true),
        PathAccess::RequiresApproval { .. }
    ));

    // 3. Traversal outside workspace (`../outside_secret.txt`) -> RequiresApproval
    assert!(matches!(
        check_read_path_access("../outside_secret.txt", Some(&ws_root), true),
        PathAccess::RequiresApproval { .. }
    ));

    // 4. Local tools execution: skips `node_modules` and never leaks `.env` in `search_files`
    let dir_out = execute_list_directory(&ws_root);
    assert!(dir_out.contains("src/"));
    assert!(dir_out.contains("node_modules"));

    let read_out = execute_read_file(&main_rs, Some(1), Some(2));
    assert!(read_out.contains("1 | fn main()"));
    assert!(read_out.contains("hello wmux"));

    let secret_search = execute_search_files(&ws_root, "super-secret-123");
    assert!(
        secret_search.contains("未找到"),
        "search_files must skip sensitive .env files, got: {secret_search}"
    );
    let code_search = execute_search_files(&ws_root, "hello wmux");
    assert!(code_search.contains("main.rs:2:"));
}

#[test]
fn sse_parser_assembles_fragmented_reasoning_content_and_tool_calls() {
    let raw_sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先检查\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"目录结构\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"我来查看一下。\"}},{\"index\":1}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\"Cargo.toml\\\"}\"}}]}}]}\n\n",
        "data: [DONE]\n\n"
    );

    let mut parser = SseStreamParser::new();
    let mut events = Vec::new();
    // Feed in tiny 13-byte chunks to stress UTF-8 and line-boundary splitting!
    for chunk in raw_sse.as_bytes().chunks(13) {
        events.extend(parser.push_bytes(chunk));
    }
    let out = parser.finish(&mut events);

    assert_eq!(out.reasoning, "先检查目录结构");
    assert_eq!(out.content, "我来查看一下。");
    assert_eq!(out.tool_calls.len(), 1);
    assert_eq!(out.tool_calls[0].id, "call_abc");
    assert_eq!(out.tool_calls[0].name, "read_file");
    assert_eq!(out.tool_calls[0].arguments, "{\"path\":\"Cargo.toml\"}");
    assert!(events.iter().any(|e| matches!(
        e,
        AiStreamEvent::ToolCallStarted { name, .. } if name == "read_file"
    )));
}

#[test]
fn prunes_conversation_in_paired_turns_and_truncates_large_outputs() {
    let msgs = vec![
        ChatMessage::user("第 1 问"),
        ChatMessage::assistant(
            "",
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "list_directory".into(),
                arguments: "{}".into(),
            }],
        ),
        ChatMessage::tool("c1", "list_directory", "dir1"),
        ChatMessage::assistant("第 1 答", "", Vec::new()),
        ChatMessage::user("第 2 问"),
        ChatMessage::assistant(
            "",
            "",
            vec![ToolCall {
                id: "c2".into(),
                name: "git_inspect".into(),
                arguments: "{}".into(),
            }],
        ),
        ChatMessage::tool("c2", "git_inspect", "clean"),
        ChatMessage::assistant("第 2 答", "", Vec::new()),
    ];

    let pruned = prune_conversation_messages(&msgs, 1);
    assert_eq!(pruned.len(), 4);
    assert_eq!(pruned[0].role, ChatRole::User);
    assert_eq!(pruned[0].content, "第 2 问");
    assert_eq!(pruned[1].tool_calls[0].id, "c2");
    assert_eq!(pruned[2].tool_call_id.as_deref(), Some("c2"));

    let many_lines: String = (1..=300)
        .map(|i| format!("line-{i}: 中文日志内容测试"))
        .collect::<Vec<_>>()
        .join("\n");
    let truncated = truncate_tool_output(&many_lines, 50, 4096);
    assert!(truncated.contains("line-1:"));
    assert!(truncated.contains("line-300:"));
    assert!(truncated.contains("已省略中间"));

    let before = "PS E:\\repo> cargo --version\ncargo 1.86.0\nPS E:\\repo>";
    let after = "PS E:\\repo> cargo --version\ncargo 1.86.0\nPS E:\\repo> cargo check\nChecking wmux v0.2.1\nFinished `dev` profile\nPS E:\\repo>";
    let delta = extract_incremental_pane_output(before, after);
    assert!(delta.contains("Checking wmux v0.2.1"));
    assert!(!delta.contains("cargo 1.86.0"));

    let segs = split_markdown_segments("请执行以下命令：\n```powershell\nGet-Process\n```\n即可查看。");
    assert_eq!(
        segs,
        vec![
            MarkdownSegment::Prose("请执行以下命令：".to_string()),
            MarkdownSegment::CodeBlock {
                language: "powershell".to_string(),
                code: "Get-Process".to_string(),
            },
            MarkdownSegment::Prose("即可查看。".to_string()),
        ]
    );
}

#[test]
fn parses_endpoints_persists_ai_config_and_redacts_secrets() {
    let ep =
        parse_chat_completions_endpoint("https://dashscope.aliyuncs.com/compatible-mode/v1")
            .unwrap();
    assert!(ep.https);
    assert_eq!(ep.host, "dashscope.aliyuncs.com");
    assert_eq!(ep.port, 443);
    assert_eq!(ep.path, "/compatible-mode/v1/chat/completions");

    let redacted = redact_secret(
        "HTTP 401 invalid token sk-secret-987654",
        Some("sk-secret-987654"),
    );
    assert!(!redacted.contains("sk-secret-987654"));
    assert!(redacted.contains("[REDACTED]"));

    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let ai = AiConfig {
        enabled: true,
        base_url: "https://api.deepseek.com/v1".to_string(),
        model: "deepseek-chat".to_string(),
        api_key: "sk-test-key-12345678".to_string(),
        auto_approve_safe: false,
        sidebar_width: 420,
        ..AiConfig::default()
    };
    AppConfig::save_ai_config_at(&cfg_path, &ai).unwrap();
    let loaded = AppConfig::from_toml(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(loaded.ai, ai);

    let mut router = KeymapRouter::new(&loaded);
    assert_eq!(
        router.handle_key(&KeyStroke::new("i", Modifiers::CTRL | Modifiers::SHIFT)),
        wmux_app::config::KeyOutcome::Action(AppAction::ToggleAiAgentMode)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("y", Modifiers::CTRL | Modifiers::SHIFT)),
        wmux_app::config::KeyOutcome::Action(AppAction::ToggleAiAssistant)
    );
    let defs = builtin_tool_definitions();
    assert_eq!(defs.len(), 13);
    assert!(
        !defs
            .iter()
            .any(|d| d["function"]["name"].as_str() == Some("open_editor")),
        "built-in open_editor tool must stay removed"
    );
}

#[cfg(windows)]
fn read_full_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut expected_total: Option<usize> = None;

    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if expected_total.is_none()
            && let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let body_start = hdr_end + 4;
            let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]);
            let content_len = hdr_str
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            expected_total = Some(body_start + content_len);
        }
        if let Some(total) = expected_total
            && buf.len() >= total
        {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[cfg(windows)]
#[test]
fn winhttp_streaming_client_supports_sse_and_auto_downgrades_when_tools_unsupported() {
    // 1. Test HTTP 400 tools-unsupported auto-downgrade to plain SSE streaming!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        // Request 1 (with `"tools"`): return HTTP 400 unsupported error
        let (mut stream1, _) = listener.accept().unwrap();
        let req1_str = read_full_http_request(&mut stream1);
        assert!(req1_str.contains("\"tools\""));
        let err_body = r#"{"error":{"message":"This model does not support tools"}}"#;
        let resp1 = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            err_body.len(),
            err_body
        );
        stream1.write_all(resp1.as_bytes()).unwrap();
        drop(stream1);

        // Request 2 (auto-downgraded without `"tools"`): stream SSE response
        let (mut stream2, _) = listener.accept().unwrap();
        let req2_str = read_full_http_request(&mut stream2);
        assert!(!req2_str.contains("\"tools\""));
        let sse_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"已降级流式\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"正常回复\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let resp2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        stream2.write_all(resp2.as_bytes()).unwrap();
    });

    let cfg = AiConfig {
        enabled: true,
        base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
        api_key: String::new(),
        model: "legacy-local-model".to_string(),
        auto_approve_safe: true,
        sidebar_width: 380,
        ..AiConfig::default()
    };
    let cancel = AtomicBool::new(false);
    let mut saw_downgrade_notice = false;
    let out = stream_ai_chat(
        &cfg,
        "system",
        &[ChatMessage::user("你好")],
        &builtin_tool_definitions(),
        &cancel,
        |ev| {
            if matches!(ev, AiStreamEvent::Notice(_)) {
                saw_downgrade_notice = true;
            }
        },
    )
    .unwrap();

    server.join().unwrap();
    assert!(saw_downgrade_notice);
    assert!(out.tools_downgraded);
    assert_eq!(out.content, "已降级流式正常回复");
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires live configured AI model in %APPDATA%\\wmux\\config.toml"]
async fn live_configured_model_drives_real_tools_and_multipane_conpty_closed_loop() {
    use std::path::PathBuf;
    use std::time::Duration;
    use wmux_app::ai::build_agent_system_prompt;
    use wmux_app::ai_tools::{
        execute_git_inspect, format_panes_list, resolve_pane_in_workspace, resolve_target_path,
    };
    use wmux_cli::client::DaemonClient;
    use wmux_protocol::ipc::{ClientKind, ClientRequest, ServerEvent, ServerResponse};
    use wmux_protocol::layout::SplitAxis;

    let app_cfg = AppConfig::load_or_create_default();
    println!(
        "[live-e2e] base_url={} | model={} | key_status={}",
        app_cfg.ai.base_url,
        app_cfg.ai.model,
        app_cfg.ai.masked_api_key()
    );
    assert!(
        app_cfg.ai.is_ready(),
        "live AI config is not ready (base_url={}, key={})",
        app_cfg.ai.base_url,
        app_cfg.ai.masked_api_key()
    );

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    let repo_root = std::fs::canonicalize(&repo_root)
        .map(|p| {
            p.to_string_lossy()
                .strip_prefix(r"\\?\")
                .map(PathBuf::from)
                .unwrap_or(p)
        })
        .unwrap_or(repo_root);

    let tmp = TempDir::new().unwrap();
    let pipe = format!(r"\\.\pipe\wmux-live-ai-e2e-{}", std::process::id());
    let snap_path = tmp.path().join("snapshot.json");

    let wmux_exe = std::path::PathBuf::from(env!("CARGO_BIN_EXE_wmux"));
    assert!(
        wmux_exe.exists(),
        "build wmux first: {}",
        wmux_exe.display()
    );

    let mut daemon_proc = std::process::Command::new(&wmux_exe)
        .arg("__daemon")
        .env("WMUX_PIPE", &pipe)
        .env("WMUX_SNAPSHOT_PATH", &snap_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn live test wmux __daemon");

    tokio::time::sleep(Duration::from_millis(350)).await;

    let mut client = DaemonClient::connect_existing(Some(pipe), ClientKind::Gui, true)
        .await
        .expect("connect to live test wmuxd");
    let mut events_rx = client.take_events_receiver().expect("events receiver");

    let (ws_id, initial_pane) = match client
        .request(ClientRequest::CreateWorkspace {
            name: Some("live-agent-e2e".to_string()),
            cwd: Some(repo_root.to_string_lossy().into_owned()),
            shell_profile_id: None,
        })
        .await
        .expect("create workspace")
    {
        ServerResponse::WorkspaceCreated { workspace, pane } => (workspace.id, pane),
        other => panic!("unexpected CreateWorkspace response: {other:?}"),
    };

    // Give PowerShell prompt hook a moment to finish initial startup.
    tokio::time::sleep(Duration::from_millis(900)).await;
    // Drain any startup events.
    while events_rx.try_recv().is_ok() {}

    let tools = builtin_tool_definitions();
    let cancel = AtomicBool::new(false);
    let sys_prompt = build_agent_system_prompt(
        &initial_pane.shell.name,
        Some(&repo_root.to_string_lossy()),
        &format!(
            "pane_id={} (短ID: {})",
            initial_pane.id,
            initial_pane.id.short()
        ),
    );

    let mut messages: Vec<ChatMessage> = Vec::new();

    // === Turn 1: Local Read-Only Tool Calling (`read_file` / `list_directory`) ===
    messages.push(ChatMessage::user(
        "请使用工具读取工作区根目录下的 Cargo.toml 文件，告诉我 workspace.members 里有哪几个 crate，以及版本号 version 是多少。",
    ));

    let mut saw_local_tool = false;
    let mut streamed_delta_count = 0usize;
    let mut turn1_reply = String::new();

    for _step in 0..6 {
        let cfg_clone = app_cfg.ai.clone();
        let sys_clone = sys_prompt.clone();
        let msgs_clone = messages.clone();
        let tools_clone = tools.clone();
        let (out, deltas) = tokio::task::spawn_blocking(move || {
            let c = AtomicBool::new(false);
            let mut cnt = 0usize;
            let res = stream_ai_chat(
                &cfg_clone,
                &sys_clone,
                &msgs_clone,
                &tools_clone,
                &c,
                |ev| {
                    if matches!(
                        ev,
                        AiStreamEvent::ContentDelta(_)
                            | AiStreamEvent::ReasoningDelta(_)
                            | AiStreamEvent::ToolCallStarted { .. }
                    ) {
                        cnt += 1;
                    }
                },
            )?;
            Ok::<_, anyhow::Error>((res, cnt))
        })
        .await
        .unwrap()
        .expect("live LLM Turn 1 call succeeded");

        streamed_delta_count += deltas;
        messages.push(ChatMessage::assistant(
            out.content.clone(),
            out.reasoning.clone(),
            out.tool_calls.clone(),
        ));

        if out.tool_calls.is_empty() {
            turn1_reply = out.content;
            break;
        }

        for tc in out.tool_calls {
            println!("[live-e2e][Turn1] tool_call: {}({})", tc.name, tc.arguments);
            saw_local_tool = true;
            let args: serde_json::Value =
                serde_json::from_str(&tc.arguments).unwrap_or_else(|_| serde_json::json!({}));
            let raw_path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let target = resolve_target_path(raw_path, Some(&repo_root));
            let result = match tc.name.as_str() {
                "read_file" => {
                    let s = args.get("start_line").and_then(|v| v.as_u64()).map(|n| n as usize);
                    let e = args.get("end_line").and_then(|v| v.as_u64()).map(|n| n as usize);
                    execute_read_file(&target, s, e)
                }
                "list_directory" => execute_list_directory(&target),
                "search_files" => {
                    let pat = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
                    execute_search_files(&target, pat)
                }
                "git_inspect" => execute_git_inspect(&repo_root, true),
                other => format!("unexpected tool in turn 1: {other}"),
            };
            messages.push(ChatMessage::tool(tc.id, tc.name, result));
        }
    }

    println!("[live-e2e][Turn1] final reply:\n{turn1_reply}");
    assert!(saw_local_tool, "expected live model to invoke at least one local tool");
    assert!(streamed_delta_count > 0, "expected live SSE deltas");
    assert!(turn1_reply.contains("wmux-app"));
    assert!(turn1_reply.contains("wmux-daemon"));
    assert!(turn1_reply.contains(env!("CARGO_PKG_VERSION")));

    // === Turn 2: Multi-Pane ConPTY Orchestration (`split_pane` + `run_command` + OSC 133;D) ===
    messages.push(ChatMessage::user(
        "接下来请先调用 split_pane 向右（direction=\"right\"）新建一个分屏；拿到新分屏 ID 后，调用 run_command 在该新分屏中执行 `rustc --version`（wait_mode=\"completion\"），最后告诉我实测输出的 rustc 版本号。",
    ));

    let mut saw_split_pane = false;
    let mut saw_run_command = false;
    let mut observed_osc133_zero = false;
    let mut turn2_reply = String::new();

    for _step in 0..8 {
        let cfg_clone = app_cfg.ai.clone();
        let sys_clone = sys_prompt.clone();
        let msgs_clone = messages.clone();
        let tools_clone = tools.clone();
        let out = tokio::task::spawn_blocking(move || {
            let c = AtomicBool::new(false);
            stream_ai_chat(&cfg_clone, &sys_clone, &msgs_clone, &tools_clone, &c, |_| {})
        })
        .await
        .unwrap()
        .expect("live LLM Turn 2 call succeeded");

        messages.push(ChatMessage::assistant(
            out.content.clone(),
            out.reasoning.clone(),
            out.tool_calls.clone(),
        ));

        if out.tool_calls.is_empty() {
            turn2_reply = out.content;
            break;
        }

        for tc in out.tool_calls {
            println!("[live-e2e][Turn2] tool_call: {}({})", tc.name, tc.arguments);
            let args: serde_json::Value =
                serde_json::from_str(&tc.arguments).unwrap_or_else(|_| serde_json::json!({}));

            let state = match client.request(ClientRequest::GetState).await.unwrap() {
                ServerResponse::State(s) => s,
                other => panic!("unexpected GetState: {other:?}"),
            };
            let ws_panes: Vec<PaneInfo> = state
                .panes
                .iter()
                .filter(|p| p.workspace_id == ws_id)
                .cloned()
                .collect();

            let tool_out = match tc.name.as_str() {
                "list_panes" => format_panes_list(&ws_panes, Some(initial_pane.id)),
                "split_pane" => {
                    saw_split_pane = true;
                    let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
                    let base_pid =
                        resolve_pane_in_workspace(raw_pid, Some(initial_pane.id), &ws_panes)
                            .unwrap();
                    let axis = match args.get("direction").and_then(|v| v.as_str()) {
                        Some("down") => SplitAxis::Vertical,
                        _ => SplitAxis::Horizontal,
                    };
                    match client
                        .request(ClientRequest::SplitPane {
                            pane_id: base_pid,
                            axis,
                            cwd: None,
                            shell_profile_id: None,
                        })
                        .await
                        .unwrap()
                    {
                        ServerResponse::PaneCreated { pane } => {
                            // Let new PowerShell ConPTY finish initial prompt hook setup.
                            tokio::time::sleep(Duration::from_millis(900)).await;
                            while events_rx.try_recv().is_ok() {}
                            format!(
                                "已成功新建分屏：pane_id={} (短ID: {}) | Shell: {}",
                                pane.id,
                                pane.id.short(),
                                pane.shell.name
                            )
                        }
                        other => panic!("unexpected SplitPane response: {other:?}"),
                    }
                }
                "run_command" => {
                    saw_run_command = true;
                    let cmd = args
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    assert_eq!(
                        classify_shell_command_risk(cmd),
                        RiskLevel::Safe,
                        "rustc --version should be classified Safe for auto-execution"
                    );
                    let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
                    let target_pid =
                        resolve_pane_in_workspace(raw_pid, Some(initial_pane.id), &ws_panes)
                            .unwrap();

                    let before = match client
                        .request(ClientRequest::CapturePane {
                            pane_id: target_pid,
                            lines: Some(80),
                        })
                        .await
                        .unwrap()
                    {
                        ServerResponse::CapturedText { text, .. } => text,
                        _ => String::new(),
                    };

                    let mut payload = cmd.as_bytes().to_vec();
                    payload.push(b'\r');
                    client
                        .request(ClientRequest::SendInput {
                            pane_id: target_pid,
                            data: payload,
                        })
                        .await
                        .unwrap();

                    // Await real OSC 133;D `PaneCommandFinished` event from PowerShell ConPTY!
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
                    let mut exit_code = None;
                    while tokio::time::Instant::now() < deadline {
                        if let Ok(Some(ev)) =
                            tokio::time::timeout(Duration::from_millis(250), events_rx.recv()).await
                            && let ServerEvent::PaneCommandFinished {
                                pane_id: pid,
                                exit_code: ec,
                            } = ev
                            && pid == target_pid
                        {
                            exit_code = Some(ec);
                            break;
                        }
                    }
                    println!("[live-e2e][Turn2] PaneCommandFinished exit_code={exit_code:?}");
                    if exit_code == Some(Some(0)) {
                        observed_osc133_zero = true;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;

                    let after = match client
                        .request(ClientRequest::CapturePane {
                            pane_id: target_pid,
                            lines: Some(80),
                        })
                        .await
                        .unwrap()
                    {
                        ServerResponse::CapturedText { text, .. } => text,
                        _ => String::new(),
                    };
                    let delta = extract_incremental_pane_output(&before, &after);
                    println!("[live-e2e][Turn2] captured incremental output:\n{delta}");
                    format!("命令执行完成 (exit_code={exit_code:?}):\n{delta}")
                }
                "capture_pane" => {
                    let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
                    let target_pid =
                        resolve_pane_in_workspace(raw_pid, Some(initial_pane.id), &ws_panes)
                            .unwrap();
                    match client
                        .request(ClientRequest::CapturePane {
                            pane_id: target_pid,
                            lines: Some(80),
                        })
                        .await
                        .unwrap()
                    {
                        ServerResponse::CapturedText { text, .. } => text,
                        _ => String::new(),
                    }
                }
                other => format!("unhandled tool: {other}"),
            };

            messages.push(ChatMessage::tool(tc.id, tc.name, tool_out));
        }
    }

    let _ = cancel;
    let _ = client.request(ClientRequest::ShutdownDaemon).await;
    let _ = daemon_proc.wait();

    println!("[live-e2e][Turn2] final reply:\n{turn2_reply}");
    assert!(saw_split_pane, "expected live model to call split_pane");
    assert!(saw_run_command, "expected live model to call run_command");
    assert!(
        observed_osc133_zero,
        "expected real PowerShell ConPTY OSC 133;D;0 completion signal"
    );
    assert!(
        turn2_reply.to_ascii_lowercase().contains("rustc") || turn2_reply.contains("1."),
        "expected final answer to report rustc version, got: {turn2_reply}"
    );
}

#[test]
fn controlled_edit_and_write_file_preserve_crlf_compute_diff_and_undo_cleanly() {
    use wmux_app::ai_tools::{
        DiffLineKind, apply_prepared_patch, check_write_path_access, compute_line_diff,
        prepare_edit_file, prepare_write_file, undo_file_patch,
    };

    let dir = TempDir::new().unwrap();
    let file_path = dir.path().join("app.rs");
    // Original file uses Windows CRLF + UTF-8 BOM.
    let orig = "\u{feff}fn main() {\r\n    let x = 1;\r\n    println!(\"{x}\");\r\n}\r\n";
    std::fs::write(&file_path, orig).unwrap();

    // 1. Trust boundary check: inside workspace -> Caution; outside or sensitive (.env) -> Destructive.
    let (_, risk_in, warn_in) = check_write_path_access("app.rs", Some(dir.path()));
    assert_eq!(risk_in, RiskLevel::Caution);
    assert!(warn_in.is_none());

    let (_, risk_secret, warn_secret) = check_write_path_access(".env", Some(dir.path()));
    assert_eq!(risk_secret, RiskLevel::Destructive);
    assert!(warn_secret.is_some());

    let (_, risk_escape, warn_escape) = check_write_path_access("../outside.txt", Some(dir.path()));
    assert_eq!(risk_escape, RiskLevel::Destructive);
    assert!(warn_escape.is_some());

    // 2. Non-unique or missing `old_text` fails clearly.
    assert!(prepare_edit_file(&file_path, "non_existent_snippet", "x").is_err());

    // 3. Unique LF `old_text` matches CRLF file, computes crisp diff, preserves BOM & CRLF on disk!
    let patch = prepare_edit_file(&file_path, "    let x = 1;", "    let x = 42;\n    let y = 2;")
        .expect("edit patch should prepare");
    assert_eq!(patch.removed_lines, 1);
    assert_eq!(patch.added_lines, 2);
    assert!(patch.diff_lines.iter().any(|l| l.kind == DiffLineKind::Delete && l.text.contains("let x = 1;")));
    assert!(patch.diff_lines.iter().any(|l| l.kind == DiffLineKind::Insert && l.text.contains("let x = 42;")));

    let undo = apply_prepared_patch(&patch).expect("apply patch");
    let written = std::fs::read_to_string(&file_path).unwrap();
    assert!(written.starts_with('\u{feff}'), "must preserve UTF-8 BOM");
    assert!(written.contains("let x = 42;\r\n    let y = 2;\r\n"), "must preserve CRLF: {written:?}");

    // 4. Undo restores exact original bytes!
    let _ = undo_file_patch(&undo).expect("undo should restore original bytes");
    assert_eq!(std::fs::read_to_string(&file_path).unwrap(), orig);

    // 5. write_file creates a new file and undo removes it cleanly.
    let new_file = dir.path().join("sub").join("new.txt");
    let w_patch = prepare_write_file(&new_file, "hello\nworld\n", false).unwrap();
    assert!(w_patch.is_new_file);
    assert_eq!(w_patch.added_lines, 2);
    let w_undo = apply_prepared_patch(&w_patch).unwrap();
    assert!(new_file.is_file());
    let _ = undo_file_patch(&w_undo).unwrap();
    assert!(!new_file.exists());

    // 6. Line diff helper sanity check.
    let diff = compute_line_diff("a\nb\nc", "a\nB\nc\nd");
    assert!(diff.iter().any(|d| d.kind == DiffLineKind::Delete && d.text == "b"));
    assert!(diff.iter().any(|d| d.kind == DiffLineKind::Insert && d.text == "B"));
    assert!(diff.iter().any(|d| d.kind == DiffLineKind::Insert && d.text == "d"));
}

#[test]
fn workspace_ai_session_persists_with_redaction_and_recovers_from_corruption() {
    use wmux_app::ai::{ChatMessage, ToolCall, redact_sensitive_tokens};
    use wmux_app::ui::ai_session::{
        AgentDisplayItem, ToolStepStatus, WorkspaceAgentSession, delete_workspace_session_at,
    };
    use wmux_protocol::model::WorkspaceId;

    // 1. Secret redaction catches Bearer tokens, OpenAI/Anthropic/DashScope sk- keys, Gemini keys, and kv tokens.
    let dirty = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret.sig\n\
                 OPENAI_API_KEY=sk-proj-1234567890abcdef1234567890\n\
                 ANTHROPIC=sk-ant-api03-abcdef1234567890abcdef\n\
                 GEMINI=AIzaSyAbCdEfGhIjKlMnOpQrStUvWxYz123456\n\
                 token=ghp_1234567890abcdef1234567890abcdef1234";
    let clean = redact_sensitive_tokens(dirty);
    assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"));
    assert!(!clean.contains("1234567890abcdef1234567890"));
    assert!(!clean.contains("AIzaSyAbCdEfGhIjKlMnOpQrStUvWxYz123456"));
    assert!(!clean.contains("ghp_1234567890abcdef"));
    assert!(clean.contains("[REDACTED]"));

    // 2. Save & reload workspace session JSON with redaction and clean streaming reset.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("ws-session.json");
    let ws_id = WorkspaceId::new();

    let mut sess = WorkspaceAgentSession::default();
    let bid = sess.alloc_item_id();
    sess.messages
        .push(ChatMessage::user("请检查配置 sk-1234567890abcdef1234567890"));
    sess.messages.push(ChatMessage::assistant(
        "已读取配置",
        "思考中...",
        vec![ToolCall {
            id: "call_1".to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"path":".env","token":"Bearer secret_token_xyz123456"}"#.to_string(),
        }],
    ));
    sess.messages
        .push(ChatMessage::tool("call_1", "read_file", "API_KEY=supersecretvalue999"));
    sess.display_items.push(AgentDisplayItem::UserBubble {
        prompt: "检查 sk-1234567890abcdef1234567890".to_string(),
        attached_screen: false,
    });
    sess.display_items.push(AgentDisplayItem::AssistantBubble {
        id: bid,
        reasoning: String::new(),
        reasoning_expanded: false,
        content: "完成分析".to_string(),
        streaming: true,
    });
    sess.display_items.push(AgentDisplayItem::ToolStep {
        call_id: "call_1".to_string(),
        name: "read_file".to_string(),
        summary: ".env".to_string(),
        status: ToolStepStatus::Completed,
        output_preview: Some("API_KEY=supersecretvalue999".to_string()),
        expanded: false,
    });

    sess.save_to_path(ws_id, &path).expect("save session");
    let raw_disk = std::fs::read_to_string(&path).unwrap();
    assert!(!raw_disk.contains("sk-1234567890abcdef1234567890"));
    assert!(!raw_disk.contains("secret_token_xyz123456"));
    assert!(!raw_disk.contains("supersecretvalue999"));

    let loaded = WorkspaceAgentSession::load_from_path(&path).expect("load session");
    assert_eq!(loaded.messages.len(), 3);
    assert_eq!(loaded.display_items.len(), 3);
    assert!(matches!(
        &loaded.display_items[1],
        AgentDisplayItem::AssistantBubble { streaming: false, .. }
    ));

    // 3. Corrupted JSON degrades gracefully to None without panic.
    std::fs::write(&path, "{not valid json!!!").unwrap();
    assert!(WorkspaceAgentSession::load_from_path(&path).is_none());

    // 4. Delete removes file cleanly.
    delete_workspace_session_at(&path);
    assert!(!path.exists());
}

#[test]
fn context_compaction_summarizes_old_turns_without_splitting_tool_pairs() {
    use wmux_app::ai::{ChatMessage, ChatRole, ToolCall, compact_conversation_messages};

    let mut msgs = Vec::new();
    for i in 0..15 {
        msgs.push(ChatMessage::user(format!("第 {i} 轮任务：检查模块 mod_{i}")));
        msgs.push(ChatMessage::assistant(
            "",
            "",
            vec![ToolCall {
                id: format!("call_{i}"),
                name: "read_file".to_string(),
                arguments: format!(r#"{{"path":"src/mod_{i}.rs"}}"#),
            }],
        ));
        msgs.push(ChatMessage::tool(
            format!("call_{i}"),
            "read_file",
            format!("mod_{i} content {}", "x".repeat(400)),
        ));
        msgs.push(ChatMessage::assistant(
            format!("第 {i} 轮分析完成：mod_{i} 正常"),
            "",
            vec![],
        ));
    }

    let original_len = msgs.len();
    let report = compact_conversation_messages(&mut msgs, 20, 48 * 1024, 10)
        .expect("should trigger compaction on 60 messages");
    assert!(report.compacted_messages > 0);
    assert!(msgs.len() < original_len);

    // First message must be the structured compaction summary.
    assert_eq!(msgs[0].role, ChatRole::System);
    assert!(msgs[0].content.contains("[历史任务上下文摘要]"));
    // Second message must start cleanly at a User boundary (never an orphaned Tool message!).
    assert_eq!(msgs[1].role, ChatRole::User);

    // Every Tool message in the retained tail must have a preceding Assistant with matching tool_call id.
    let mut active_ids = std::collections::HashSet::new();
    for m in &msgs[1..] {
        match m.role {
            ChatRole::Assistant => {
                active_ids.clear();
                for tc in &m.tool_calls {
                    active_ids.insert(tc.id.clone());
                }
            }
            ChatRole::Tool => {
                let id = m.tool_call_id.as_deref().unwrap_or("");
                assert!(
                    active_ids.contains(id),
                    "orphaned tool result `{id}` after compaction"
                );
            }
            _ => active_ids.clear(),
        }
    }
}

#[test]
fn ai_config_multi_profile_and_mcp_round_trip_and_switching() {
    use wmux_app::config::{AiProtocol, AppConfig};

    let raw = r#"
theme = "tokyo_night"

[ai]
enabled = true
protocol = "open_ai_compatible"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
model = "qwen-plus"
api_key = "sk-top"
active_profile = "Claude Sonnet"

[[ai.profiles]]
name = "Claude Sonnet"
protocol = "anthropic_messages"
base_url = "https://api.anthropic.com"
model = "claude-sonnet-4-20250514"
api_key = "sk-ant-123"

[[ai.profiles]]
name = "Gemini Flash"
protocol = "gemini"
base_url = "https://generativelanguage.googleapis.com/v1beta"
model = "gemini-2.5-flash"
api_key = "AIza-test"

[[ai.mcp_servers]]
name = "local-tools"
command = "node"
args = ["server.js"]
enabled = true
"#;

    let mut cfg = AppConfig::from_toml(raw).expect("parse multi-profile toml");
    assert_eq!(cfg.ai.profiles.len(), 2);
    assert_eq!(cfg.ai.mcp_servers.len(), 1);

    let eff = cfg.ai.effective_config();
    assert_eq!(eff.protocol, AiProtocol::AnthropicMessages);
    assert_eq!(eff.model, "claude-sonnet-4-20250514");
    assert_eq!(eff.api_key, "sk-ant-123");

    assert!(cfg.ai.switch_profile(Some("Gemini Flash")));
    let eff2 = cfg.ai.effective_config();
    assert_eq!(eff2.protocol, AiProtocol::Gemini);
    assert_eq!(eff2.model, "gemini-2.5-flash");

    // Saving `[ai]` must preserve `theme`, `[[ai.profiles]]`, and `[[ai.mcp_servers]]`.
    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(&cfg_path, raw).unwrap();
    AppConfig::save_ai_config_at(&cfg_path, &cfg.ai).expect("save_ai_config_at");
    let reloaded = AppConfig::from_toml(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(reloaded.theme, "tokyo_night");
    assert_eq!(reloaded.ai.active_profile.as_deref(), Some("Gemini Flash"));
    assert_eq!(reloaded.ai.profiles.len(), 2);
    assert_eq!(reloaded.ai.mcp_servers.len(), 1);
    assert_eq!(reloaded.ai.mcp_servers[0].name, "local-tools");
}

#[cfg(windows)]
#[test]
fn native_anthropic_and_gemini_sse_streaming_over_winhttp() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use wmux_app::ai::{AiStreamEvent, ChatMessage, stream_ai_chat};
    use wmux_app::ai_tools::builtin_tool_definitions;
    use wmux_app::config::{AiConfig, AiProtocol};

    // 1. Mock Anthropic Messages API SSE endpoint (verifies x-api-key, anthropic-version, thinking + text + tool_use).
    let anth_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let anth_addr = anth_listener.local_addr().unwrap();
    let anth_server = std::thread::spawn(move || {
        let (mut stream, _) = anth_listener.accept().unwrap();
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
        let req_lower = req.to_ascii_lowercase();
        assert!(req.contains("POST /v1/messages "), "bad anthropic path: {req}");
        assert!(req_lower.contains("x-api-key: sk-ant-mock"), "missing x-api-key: {req}");
        assert!(req_lower.contains("anthropic-version: 2023-06-01"), "missing anthropic-version: {req}");

        let sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"先检查目录\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"好的，马上列出\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"list_directory\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\".\\\"}\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let anth_cfg = AiConfig {
        protocol: AiProtocol::AnthropicMessages,
        base_url: format!("http://127.0.0.1:{}", anth_addr.port()),
        api_key: "sk-ant-mock".to_string(),
        model: "claude-sonnet-4-20250514".to_string(),
        ..AiConfig::default()
    };
    let cancel = AtomicBool::new(false);
    let mut anth_events = Vec::new();
    let anth_out = stream_ai_chat(
        &anth_cfg,
        "system",
        &[ChatMessage::user("列出目录")],
        &builtin_tool_definitions(),
        &cancel,
        |ev| anth_events.push(ev),
    )
    .expect("anthropic stream should succeed");
    anth_server.join().unwrap();

    assert_eq!(anth_out.reasoning, "先检查目录");
    assert_eq!(anth_out.content, "好的，马上列出");
    assert_eq!(anth_out.tool_calls.len(), 1);
    assert_eq!(anth_out.tool_calls[0].id, "toolu_01");
    assert_eq!(anth_out.tool_calls[0].name, "list_directory");
    assert!(anth_out.tool_calls[0].arguments.contains(r#""path":".""#));
    assert!(anth_events.iter().any(|e| matches!(e, AiStreamEvent::ReasoningDelta(_))));

    // 2. Mock Google Gemini SSE endpoint (verifies x-goog-api-key, streamGenerateContent?alt=sse, text + functionCall).
    let gem_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let gem_addr = gem_listener.local_addr().unwrap();
    let gem_server = std::thread::spawn(move || {
        let (mut stream, _) = gem_listener.accept().unwrap();
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
        let req_lower = req.to_ascii_lowercase();
        assert!(
            req.contains("POST /v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse "),
            "bad gemini path: {req}"
        );
        assert!(
            req_lower.contains("x-goog-api-key: aiza-mock-key"),
            "missing x-goog-api-key: {req}"
        );

        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"正在查看状态\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"git_inspect\",\"args\":{\"path\":\".\"}}}]}}]}\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let gem_cfg = AiConfig {
        protocol: AiProtocol::Gemini,
        base_url: format!("http://127.0.0.1:{}/v1beta", gem_addr.port()),
        api_key: "AIza-mock-key".to_string(),
        model: "gemini-2.5-flash".to_string(),
        ..AiConfig::default()
    };
    let gem_out = stream_ai_chat(
        &gem_cfg,
        "system",
        &[ChatMessage::user("看看 git 状态")],
        &builtin_tool_definitions(),
        &cancel,
        |_| {},
    )
    .expect("gemini stream should succeed");
    gem_server.join().unwrap();

    assert_eq!(gem_out.content, "正在查看状态");
    assert_eq!(gem_out.tool_calls.len(), 1);
    assert_eq!(gem_out.tool_calls[0].name, "git_inspect");
    assert!(gem_out.tool_calls[0].arguments.contains(r#""path":".""#));
}

#[cfg(windows)]
#[test]
fn stdio_mcp_client_discovers_invokes_tools_and_enforces_timeout() {
    use std::collections::HashMap;
    use wmux_app::config::McpServerConfig;
    use wmux_app::mcp_client::{
        call_server_tool_blocking, list_server_tools_blocking, mcp_tool_to_openai_schema,
    };

    let dir = TempDir::new().unwrap();
    let script_path = dir.path().join("mock_mcp.ps1");
    // Tiny JSON-RPC 2.0 Stdio MCP server implemented in Windows PowerShell.
    let ps_script = r#"
[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
while ($null -ne ($line = [Console]::In.ReadLine())) {
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $req = $line | ConvertFrom-Json
    if ($req.method -eq 'initialize') {
        $resp = @{ jsonrpc='2.0'; id=$req.id; result=@{ protocolVersion='2024-11-05'; capabilities=@{ tools=@{} }; serverInfo=@{ name='mock'; version='1.0' } } } | ConvertTo-Json -Compress -Depth 6
        [Console]::Out.WriteLine($resp)
        [Console]::Out.Flush()
    } elseif ($req.method -eq 'tools/list') {
        $resp = @{
            jsonrpc='2.0'; id=$req.id;
            result=@{
                tools=@(
                    @{
                        name='echo_upper';
                        description='Uppercase input text';
                        inputSchema=@{
                            type='object';
                            properties=@{ text=@{ type='string' } };
                            required=@('text')
                        }
                    }
                )
            }
        } | ConvertTo-Json -Compress -Depth 8
        [Console]::Out.WriteLine($resp)
        [Console]::Out.Flush()
    } elseif ($req.method -eq 'tools/call') {
        $txt = [string]$req.params.arguments.text
        $out = $txt.ToUpperInvariant()
        $resp = @{
            jsonrpc='2.0'; id=$req.id;
            result=@{
                content=@(@{ type='text'; text="UPPER:$out" })
            }
        } | ConvertTo-Json -Compress -Depth 6
        [Console]::Out.WriteLine($resp)
        [Console]::Out.Flush()
    }
}
"#;
    std::fs::write(&script_path, ps_script).unwrap();

    let cfg = McpServerConfig {
        name: "mock-local".to_string(),
        command: "powershell.exe".to_string(),
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            script_path.to_string_lossy().into_owned(),
        ],
        env: HashMap::new(),
        enabled: true,
    };

    // 1. tools/list discovery + OpenAI schema conversion
    let tools = list_server_tools_blocking(&cfg, 10_000).expect("list MCP tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].server_name, "mock-local");
    assert_eq!(tools[0].tool_name, "echo_upper");
    assert_eq!(tools[0].namespaced_name, "mcp__mock_local__echo_upper");
    let schema = mcp_tool_to_openai_schema(&tools[0]);
    assert_eq!(schema["function"]["name"], "mcp__mock_local__echo_upper");

    // 2. tools/call invocation
    let reply = call_server_tool_blocking(
        &cfg,
        "echo_upper",
        &serde_json::json!({ "text": "hello wmux" }),
        10_000,
    )
    .expect("call MCP tool");
    assert!(reply.contains("UPPER:HELLO WMUX"), "unexpected MCP reply: {reply}");

    // 3. Timeout protection kills hung MCP subprocess cleanly
    let hang_cfg = McpServerConfig {
        name: "hung".to_string(),
        command: "powershell.exe".to_string(),
        args: vec![
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            "Start-Sleep -Seconds 30".to_string(),
        ],
        env: HashMap::new(),
        enabled: true,
    };
    let err = list_server_tools_blocking(&hang_cfg, 500).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("超时") || msg.to_ascii_lowercase().contains("timeout"),
        "expected timeout error, got: {msg}"
    );
}

#[test]
fn review_regressions_security_compaction_toctou_profiles_and_cmd_wrapping() {
    use std::sync::atomic::AtomicBool;
    use wmux_app::ai::{
        ChatMessage, ChatRole, ToolCall, compact_conversation_messages,
        prune_conversation_messages, redact_sensitive_tokens,
    };
    use wmux_app::ai_tools::{
        apply_prepared_patch, check_write_path_access, is_sensitive_filename, prepare_edit_file,
        prepare_write_file, undo_file_patch, wrap_cmd_completion_command,
    };
    use wmux_app::config::{AiConfig, AiModelProfile, AiProtocol, McpServerConfig};
    use wmux_app::mcp_client::discover_all_mcp_tools;
    use wmux_app::ui::ai_session::WorkspaceAgentSession;
    use wmux_protocol::model::WorkspaceId;

    // 1. Cross-provider key isolation: profile with empty `api_key` must NOT inherit top-level `[ai].api_key`.
    let cfg = AiConfig {
        protocol: AiProtocol::OpenAiCompatible,
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
        model: "qwen-plus".to_string(),
        api_key: "sk-dashscope-top-secret".to_string(),
        active_profile: Some("Claude".to_string()),
        profiles: vec![AiModelProfile {
            name: "Claude".to_string(),
            protocol: AiProtocol::AnthropicMessages,
            base_url: "https://api.anthropic.com".to_string(),
            model: "claude-sonnet-4-20250514".to_string(),
            api_key: String::new(),
        }],
        ..AiConfig::default()
    };
    let eff = cfg.effective_config();
    assert_eq!(eff.protocol, AiProtocol::AnthropicMessages);
    assert!(
        eff.api_key.is_empty(),
        "empty profile api_key must not inherit top-level provider key"
    );

    // 2. JSON-quoted secrets, HTTP headers, Basic auth, and custom non-prefixed configured keys are all redacted.
    let json_dirty = r#"{"api_key": "my_super_secret_json_val", "password": "pw_secret_99999"}
\"token\": \"escaped_secret_token_8888\"
x-api-key: custom_anthropic_proxy_key_123
x-goog-api-key: custom_gemini_proxy_key_456
Authorization: Basic dXNlcjpwYXNzd29yZA==
raw_custom: MY_CUSTOM_UNPREFIXED_KEY_XYZ"#;
    let redacted = redact_sensitive_tokens(json_dirty);
    assert!(!redacted.contains("my_super_secret_json_val"));
    assert!(!redacted.contains("pw_secret_99999"));
    assert!(!redacted.contains("escaped_secret_token_8888"));
    assert!(!redacted.contains("custom_anthropic_proxy_key_123"));
    assert!(!redacted.contains("custom_gemini_proxy_key_456"));
    assert!(!redacted.contains("dXNlcjpwYXNzd29yZA=="));

    let dir = TempDir::new().unwrap();
    let sess_path = dir.path().join("sess.json");
    let mut sess = WorkspaceAgentSession::default();
    sess.messages
        .push(ChatMessage::user("leaked MY_CUSTOM_UNPREFIXED_KEY_XYZ"));
    sess.save_to_path_with_secrets(
        WorkspaceId::new(),
        &sess_path,
        &["MY_CUSTOM_UNPREFIXED_KEY_XYZ".to_string()],
    )
    .unwrap();
    let disk_json = std::fs::read_to_string(&sess_path).unwrap();
    assert!(!disk_json.contains("MY_CUSTOM_UNPREFIXED_KEY_XYZ"));

    // 3. Windows ADS / trailing space / trailing dot sensitive filename detection.
    assert!(is_sensitive_filename(std::path::Path::new(".env ")));
    assert!(is_sensitive_filename(std::path::Path::new(".env.")));
    assert!(is_sensitive_filename(std::path::Path::new(".env::$DATA")));
    assert!(is_sensitive_filename(std::path::Path::new("credentials.json.")));
    let (_, risk_ads, _) = check_write_path_access(".env::$DATA", Some(dir.path()));
    assert_eq!(risk_ads, RiskLevel::Destructive);

    // 4. TOCTOU external-edit protection on approve & undo + no-op edit rejection + no double BOM.
    let f = dir.path().join("bom.txt");
    std::fs::write(&f, "\u{feff}line1\r\nline2\r\n").unwrap();
    assert!(prepare_edit_file(&f, "line1", "line1").is_err(), "no-op edit must fail");
    let patch_bom = prepare_write_file(&f, "\u{feff}line1\nline3\n", false).unwrap();
    assert!(
        !patch_bom.new_bytes.starts_with(&[0xEF, 0xBB, 0xBF, 0xEF, 0xBB, 0xBF]),
        "must not write double UTF-8 BOM"
    );
    let patch1 = prepare_edit_file(&f, "line2", "line2_edited").unwrap();
    // Simulate external modification before approval -> apply MUST refuse!
    std::fs::write(&f, "\u{feff}line1\r\nexternal_edit\r\n").unwrap();
    assert!(apply_prepared_patch(&patch1).is_err(), "TOCTOU apply must reject externally modified file");
    // Re-prepare, apply, then externally modify before undo -> undo MUST refuse!
    let patch2 = prepare_edit_file(&f, "external_edit", "ai_edit").unwrap();
    let undo2 = apply_prepared_patch(&patch2).unwrap();
    std::fs::write(&f, "\u{feff}line1\r\nuser_followup\r\n").unwrap();
    assert!(undo_file_patch(&undo2).is_err(), "TOCTOU undo must reject externally modified file");

    // 5. Compaction idempotency (no infinite loop, no duplicate headers, preserved across prune).
    let mut long_msgs = vec![ChatMessage::user("主任务")];
    for i in 0..8 {
        long_msgs.push(ChatMessage::assistant(
            "",
            "",
            vec![ToolCall {
                id: format!("c{i}"),
                name: "read_file".to_string(),
                arguments: "{}".to_string(),
            }],
        ));
        long_msgs.push(ChatMessage::tool(
            format!("c{i}"),
            "read_file",
            format!("step {i} {}", "a".repeat(200)),
        ));
    }
    let r1 = compact_conversation_messages(&mut long_msgs, 6, 1024, 4).expect("single-turn should compact");
    assert!(r1.compacted_messages >= 2);
    // Repeated compaction with generous limits shouldn't loop; and even if triggered again, header appears once.
    let _ = compact_conversation_messages(&mut long_msgs, 1, 10, 4);
    assert_eq!(
        long_msgs[0].content.matches("以下为本工作区早前对话的自动压缩要点").count(),
        1,
        "summary header must not duplicate"
    );
    let pruned = prune_conversation_messages(&long_msgs, 1);
    assert_eq!(pruned[0].role, ChatRole::System, "prune must retain leading summary");

    // 6. CMD wrapper skips `if`/`for`/`rem`/`::`/unbalanced quotes and strips trailing `&`.
    assert_eq!(wrap_cmd_completion_command("if exist a echo b"), "if exist a echo b");
    assert_eq!(wrap_cmd_completion_command("for %i in (1 2) do echo %i"), "for %i in (1 2) do echo %i");
    assert_eq!(wrap_cmd_completion_command("rem hello"), "rem hello");
    assert_eq!(wrap_cmd_completion_command(":: comment"), ":: comment");
    let wrapped_amp = wrap_cmd_completion_command("echo hi &");
    assert!(!wrapped_amp.contains("& &"), "must not emit double ampersand: {wrapped_amp}");
    assert!(wrapped_amp.contains("133;D;"));

    // 7. MCP discovery isolates broken servers cleanly without panicking.
    let bad_srv = McpServerConfig {
        name: "missing-bin".to_string(),
        command: "definitely_nonexistent_mcp_binary_xyz_999".to_string(),
        args: vec![],
        env: std::collections::HashMap::new(),
        enabled: true,
    };
    let (tools, warnings) = discover_all_mcp_tools(&[bad_srv], 500, &AtomicBool::new(false));
    assert!(tools.is_empty());
    assert_eq!(warnings.len(), 1);
}

#[cfg(windows)]
#[test]
fn gemini_omits_empty_parameters_for_list_panes_and_surfaces_stream_errors() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use wmux_app::ai::{ChatMessage, stream_ai_chat};
    use wmux_app::ai_tools::builtin_tool_definitions;
    use wmux_app::config::{AiConfig, AiProtocol};

    // Verify `list_panes` (empty `properties: {}`) does NOT send empty `parameters` to Gemini,
    // and verify top-level SSE `"error"` payload is returned as Err instead of silent empty reply.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let (header_end, content_len) = loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break (raw.len(), 0usize);
            }
            raw.extend_from_slice(&chunk[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdrs = String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
                let cl = hdrs
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                break (pos + 4, cl);
            }
        };
        while raw.len() < header_end + content_len {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        let req_json: serde_json::Value = serde_json::from_slice(&raw[header_end..]).unwrap();
        let decls = req_json["tools"][0]["functionDeclarations"]
            .as_array()
            .expect("functionDeclarations");
        let list_panes = decls
            .iter()
            .find(|d| d["name"] == "list_panes")
            .expect("list_panes declaration");
        assert!(
            list_panes.get("parameters").is_none(),
            "Gemini must omit empty `parameters` on list_panes: {list_panes}"
        );

        let sse = "data: {\"error\":{\"code\":429,\"message\":\"quota exceeded\"}}\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let cfg = AiConfig {
        protocol: AiProtocol::Gemini,
        base_url: format!("http://127.0.0.1:{}/v1beta", addr.port()),
        api_key: "AIza-test".to_string(),
        model: "gemini-2.5-flash".to_string(),
        ..AiConfig::default()
    };
    let err = stream_ai_chat(
        &cfg,
        "system",
        &[ChatMessage::user("hi")],
        &builtin_tool_definitions(),
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap_err();
    server.join().unwrap();
    assert!(
        format!("{err:#}").contains("quota exceeded"),
        "expected SSE error surfaced, got: {err:#}"
    );
}

#[test]
fn git_readonly_allowlist_supports_global_flags_and_worktree_list() {
    assert_eq!(
        classify_shell_command_risk("git --no-optional-locks status"),
        RiskLevel::Safe
    );
    assert_eq!(
        classify_shell_command_risk("git -C E:/repo --no-pager log -n 5"),
        RiskLevel::Safe
    );
    assert_eq!(
        classify_shell_command_risk("git worktree list --porcelain"),
        RiskLevel::Safe
    );
    assert_eq!(
        classify_shell_command_risk("git config --list"),
        RiskLevel::Safe
    );
    assert_eq!(
        classify_shell_command_risk("git symbolic-ref --short HEAD"),
        RiskLevel::Safe
    );

    // Unsafe global flags or mutating subcommands must NOT be classified Safe.
    assert_eq!(
        classify_shell_command_risk("git -c core.pager=calc status"),
        RiskLevel::Caution
    );
    assert_eq!(
        classify_shell_command_risk("git config user.name evil"),
        RiskLevel::Caution
    );
    assert_eq!(
        classify_shell_command_risk("git symbolic-ref -d HEAD"),
        RiskLevel::Caution
    );
    assert_eq!(
        classify_shell_command_risk("git checkout main"),
        RiskLevel::Caution
    );
}

#[test]
fn git_inspect_reports_stale_index_lock_and_ongoing_merge_without_locking() {
    use wmux_app::ai_tools::execute_git_inspect;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let repo = std::env::temp_dir().join(format!(
        "wmux_ai_git_lock_test_{}_{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&repo).expect("create temp repo dir");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .expect("git init");
    assert!(init.success());

    let lock_path = repo.join(".git").join("index.lock");
    std::fs::write(&lock_path, b"stale").expect("create index.lock");
    std::fs::write(repo.join(".git").join("MERGE_HEAD"), b"deadbeef\n").expect("create MERGE_HEAD");

    let report = execute_git_inspect(&repo, false);
    assert!(
        report.contains("index.lock"),
        "expected index.lock diagnostic in report: {report}"
    );
    assert!(
        report.contains("MERGE"),
        "expected ongoing merge state in report: {report}"
    );
    assert!(
        report.contains("git status"),
        "expected git status section even when index.lock exists: {report}"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn direct_shell_command_captures_stdout_stderr_and_exit_code() {
    use wmux_app::ai_tools::execute_direct_shell_command;

    let tmp = TempDir::new().unwrap();
    let ok_res = execute_direct_shell_command(
        "Write-Output 'WMUX_DIRECT_OK'",
        Some(tmp.path()),
        None,
        10_000,
        None,
    );
    assert!(ok_res.spawn_error.is_none(), "spawn error: {:?}", ok_res.spawn_error);
    assert!(!ok_res.timed_out);
    assert!(!ok_res.cancelled);
    assert_eq!(ok_res.exit_code, Some(0));
    assert!(
        ok_res.stdout.contains("WMUX_DIRECT_OK"),
        "unexpected stdout: {}",
        ok_res.stdout
    );

    let fail_res = execute_direct_shell_command(
        "[Console]::Error.WriteLine('WMUX_ERR_LINE'); exit 7",
        Some(tmp.path()),
        None,
        10_000,
        None,
    );
    assert_eq!(fail_res.exit_code, Some(7));
    assert!(
        fail_res.stderr.contains("WMUX_ERR_LINE"),
        "unexpected stderr: {}",
        fail_res.stderr
    );
}

#[test]
fn turn_tool_loop_guard_warns_on_second_and_circuit_breaks_on_third_identical_call() {
    use wmux_app::ui::ai_session::{ToolLoopVerdict, TurnToolLoopGuard};

    let mut guard = TurnToolLoopGuard::default();

    // Canonicalized JSON key ordering treats reordered args as identical.
    assert_eq!(
        guard.check_before_execute("c1", "run_command", r#"{"command":"git status","wait_mode":"completion"}"#),
        ToolLoopVerdict::Allow
    );
    assert!(!guard.take_repeat_warning("c1"));
    assert!(!guard.record_outcome("c1", "run_command", false));

    assert_eq!(
        guard.check_before_execute("c2", "run_command", r#"{"wait_mode":"completion","command":"git status"}"#),
        ToolLoopVerdict::WarnRepeat { count: 2 }
    );
    assert!(guard.take_repeat_warning("c2"));
    assert!(!guard.record_outcome("c2", "run_command", false));

    assert_eq!(
        guard.check_before_execute("c3", "run_command", r#"{"command":"git status","wait_mode":"completion"}"#),
        ToolLoopVerdict::CircuitBreak {
            count: 3,
            reason: "identical_call_loop"
        }
    );

    // Reset clears loop history for the next user turn, and 3 consecutive identical errors also trip circuit breaker.
    guard.reset();
    for (idx, cid) in ["e1", "e2", "e3"].iter().enumerate() {
        let _ = guard.check_before_execute(cid, "git_inspect", "{}");
        let tripped = guard.record_outcome(cid, "git_inspect", true);
        assert_eq!(tripped, idx == 2);
    }
}

#[test]
fn ai_permission_mode_three_tier_roundtrip_and_legacy_compat() {
    use wmux_app::config::{AiConfig, AiPermissionMode, AppConfig};

    // Legacy config without `permission_mode` falls back to `auto_approve_safe`.
    let legacy_safe = AppConfig::from_toml("[ai]\nauto_approve_safe = true\n").unwrap();
    assert_eq!(
        legacy_safe.ai.effective_permission_mode(),
        AiPermissionMode::AutoSafe
    );
    assert!(!legacy_safe.ai.is_full_auto());

    let legacy_manual = AppConfig::from_toml("[ai]\nauto_approve_safe = false\n").unwrap();
    assert_eq!(
        legacy_manual.ai.effective_permission_mode(),
        AiPermissionMode::Manual
    );

    // Cycling order: Manual -> AutoSafe -> FullAuto -> Manual.
    assert_eq!(AiPermissionMode::Manual.next(), AiPermissionMode::AutoSafe);
    assert_eq!(AiPermissionMode::AutoSafe.next(), AiPermissionMode::FullAuto);
    assert_eq!(AiPermissionMode::FullAuto.next(), AiPermissionMode::Manual);

    // Explicit `full_auto` persists cleanly and reloads identically.
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let mut ai = AiConfig::default();
    ai.set_permission_mode(AiPermissionMode::FullAuto);
    assert!(ai.is_full_auto());
    assert!(ai.auto_approve_safe);

    AppConfig::save_ai_config_at(&cfg_path, &ai).unwrap();
    let raw = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(raw.contains(r#"permission_mode = "full_auto""#));
    let loaded = AppConfig::from_toml(&raw).unwrap();
    assert_eq!(
        loaded.ai.effective_permission_mode(),
        AiPermissionMode::FullAuto
    );
    assert!(loaded.ai.is_full_auto());
}

#[test]
fn compaction_preserves_tool_targets_and_loop_guard_survives_step_continue() {
    use wmux_app::ai::{ChatMessage, ToolCall, compact_conversation_messages};
    use wmux_app::ui::ai_session::{ToolLoopVerdict, TurnToolLoopGuard};

    // 1. Compaction keeps exact file path & command targets so the agent doesn't re-read files after compaction.
    let mut msgs = vec![
        ChatMessage::user("跑 E:\\AI\\agent_learn 里的 demo3.py"),
        ChatMessage::assistant(
            "",
            "先读取 demo3.py",
            vec![ToolCall {
                id: "tc-read".to_string(),
                name: "read_file".to_string(),
                arguments: r#"{"path":"E:\\AI\\agent_learn\\course_three\\demo3.py"}"#.to_string(),
            }],
        ),
        ChatMessage::tool("tc-read", "read_file", "1 | import os\n".repeat(40)),
        ChatMessage::assistant(
            "",
            "",
            vec![ToolCall {
                id: "tc-run".to_string(),
                name: "run_command".to_string(),
                arguments: r#"{"command":"python course_three/demo3.py"}"#.to_string(),
            }],
        ),
        ChatMessage::tool("tc-run", "run_command", "OK\n".repeat(40)),
        ChatMessage::assistant("已读完并运行。", "", vec![]),
        ChatMessage::user("继续检查 demo3_openai.py"),
        ChatMessage::assistant("好的。", "", vec![]),
    ];
    let rep = compact_conversation_messages(&mut msgs, 4, 200, 2).expect("must compact");
    assert!(rep.compacted_messages > 0);
    let summary = &msgs[0].content;
    assert!(
        summary.contains(r"read_file(E:\AI\agent_learn\course_three\demo3.py)"),
        "compaction summary must retain read file path: {summary}"
    );
    assert!(
        summary.contains("run_command(python course_three/demo3.py)"),
        "compaction summary must retain command target: {summary}"
    );

    // 2. Loop guard normalizes Windows paths, persists across step-limit continue, and resets reads on write.
    let mut guard = TurnToolLoopGuard::default();
    assert_eq!(
        guard.check_before_execute(
            "r1",
            "read_file",
            r#"{"path":"E:\\AI\\agent_learn\\demo3.py"}"#
        ),
        ToolLoopVerdict::Allow
    );
    guard.continue_after_step_limit();
    assert_eq!(
        guard.check_before_execute(
            "r2",
            "read_file",
            r#"{"path":"e:/ai/agent_learn/demo3.py"}"#
        ),
        ToolLoopVerdict::WarnRepeat { count: 2 }
    );
    assert_eq!(
        guard.check_before_execute(
            "r3",
            "read_file",
            r#"{"path":"E:\\AI\\agent_learn\\demo3.py\\"}"#
        ),
        ToolLoopVerdict::CircuitBreak {
            count: 3,
            reason: "identical_call_loop"
        }
    );

    // After a file write, read counts are invalidated so verifying the edited file is allowed.
    guard.invalidate_readonly_counts();
    assert_eq!(
        guard.check_before_execute(
            "r4",
            "read_file",
            r#"{"path":"E:\\AI\\agent_learn\\demo3.py"}"#
        ),
        ToolLoopVerdict::Allow
    );
}

#[test]
fn cwd_sanitization_and_effective_cwd_precedence_prefer_active_pane() {
    use std::path::PathBuf;
    use wmux_app::ai_tools::{
        extract_prompt_cwd_from_screen, msys_path_to_windows, resolve_effective_cwd,
        sanitize_cwd_string,
    };

    // PowerShell FileSystem provider prefix, file:// URI with %20 & UTF-8 Chinese, verbatim \\?\
    assert_eq!(
        sanitize_cwd_string(r"Microsoft.PowerShell.Core\FileSystem::E:\work\repo").as_deref(),
        Some(r"E:\work\repo")
    );
    assert_eq!(
        sanitize_cwd_string("file:///E:/work/my%20dir/%E6%B5%8B%E8%AF%95").as_deref(),
        Some(r"E:\work\my dir\测试")
    );
    assert_eq!(
        sanitize_cwd_string(r"\\?\D:\projects\wmux").as_deref(),
        Some(r"D:\projects\wmux")
    );
    assert_eq!(
        sanitize_cwd_string("/E:/work/demo").as_deref(),
        Some(r"E:\work\demo")
    );
    assert_eq!(
        sanitize_cwd_string("/home/alice/project").as_deref(),
        Some("/home/alice/project")
    );
    assert_eq!(sanitize_cwd_string("   \"\"  "), None);

    // MSYS2 / Git Bash path conversion
    assert_eq!(
        msys_path_to_windows("/e/AiTool/Tmux").as_deref(),
        Some(r"E:\AiTool\Tmux")
    );
    assert_eq!(msys_path_to_windows("/c").as_deref(), Some(r"C:\"));
    assert_eq!(msys_path_to_windows("/home/alice"), None);

    // Strict precedence: pane_cwd > active_block_cwd > latest_block_cwd > workspace_cwd
    assert_eq!(
        resolve_effective_cwd(
            Some(r"E:\pane_dir"),
            Some(r"E:\active_blk"),
            Some(r"E:\latest_blk"),
            Some(r"E:\ws_dir"),
        ),
        Some(PathBuf::from(r"E:\pane_dir"))
    );
    assert_eq!(
        resolve_effective_cwd(
            None,
            Some(r"Microsoft.PowerShell.Core\FileSystem::E:\active_blk"),
            Some(r"E:\latest_blk"),
            Some(r"E:\ws_dir"),
        ),
        Some(PathBuf::from(r"E:\active_blk"))
    );
    assert_eq!(
        resolve_effective_cwd(None, None, Some(r"E:\latest_blk"), Some(r"E:\ws_dir")),
        Some(PathBuf::from(r"E:\latest_blk"))
    );
    assert_eq!(
        resolve_effective_cwd(None, None, None, Some(r"E:\ws_dir")),
        Some(PathBuf::from(r"E:\ws_dir"))
    );

    // Live screen prompt fallback: works on idle prompt, ignores command output & alt-screen
    let tmp = TempDir::new().unwrap();
    let dir_str = tmp.path().to_string_lossy().into_owned();
    let idle_prompt_screen = TerminalScreen {
        pane_id: PaneId::new(),
        seq: 0,
        cols: 120,
        rows: 2,
        display_offset: 0,
        history_size: 0,
        cursor: CursorSnapshot {
            col: 0,
            row: 1,
            visible: true,
        },
        rows_data: vec![
            make_row("output line", 120),
            make_row(&format!("PS {dir_str}> "), 120),
        ],
        title: "PowerShell".to_string(),
        bracketed_paste: false,
        alt_screen: false,
        active_start_row: None,
    };
    assert_eq!(
        extract_prompt_cwd_from_screen(&idle_prompt_screen).as_deref(),
        Some(dir_str.as_str())
    );

    // Non-empty text after `>` (command output) and alt_screen must NOT be treated as prompt CWD
    let output_line_screen = TerminalScreen {
        rows_data: vec![
            make_row("header", 120),
            make_row(&format!("PS {dir_str}> echo fake"), 120),
        ],
        ..idle_prompt_screen.clone()
    };
    assert_eq!(extract_prompt_cwd_from_screen(&output_line_screen), None);

    let alt_screen = TerminalScreen {
        alt_screen: true,
        ..idle_prompt_screen
    };
    assert_eq!(extract_prompt_cwd_from_screen(&alt_screen), None);
}

#[test]
fn direct_shell_command_plan_preserves_cwd_for_powershell_git_bash_and_wsl() {
    use std::path::Path;
    use wmux_app::ai_tools::{execute_direct_shell_command, plan_direct_shell_command};

    let tmp = TempDir::new().unwrap();
    let target_dir = tmp.path().join("测试 目录");
    std::fs::create_dir_all(&target_dir).unwrap();

    // 1. PowerShell: real subprocess runs in exact target dir (including spaces + Chinese chars)
    let ps_profile = ShellProfile {
        id: "powershell".to_string(),
        name: "Windows PowerShell".to_string(),
        program: "powershell.exe".to_string(),
        args: Vec::new(),
        env: Vec::new(),
    };
    let res = execute_direct_shell_command(
        "(Get-Location).Path",
        Some(&target_dir),
        Some(&ps_profile),
        15_000,
        None,
    );
    assert!(res.spawn_error.is_none(), "spawn error: {:?}", res.spawn_error);
    assert_eq!(res.exit_code, Some(0));
    let expected_canon = std::fs::canonicalize(&target_dir).unwrap();
    let actual_canon = std::fs::canonicalize(res.stdout.trim()).unwrap();
    assert_eq!(
        actual_canon, expected_canon,
        "PowerShell direct command executed in wrong directory: got `{}`, expected `{}`",
        res.stdout.trim(),
        target_dir.display()
    );
    assert_eq!(
        res.executed_cwd.as_deref(),
        Some(target_dir.to_string_lossy().as_ref())
    );

    // 2. Non-existent or missing explicit CWD must fail explicitly instead of silently running in wmux.exe's dir!
    let missing_dir = tmp.path().join("does_not_exist_999");
    let err = plan_direct_shell_command("Get-Location", Some(&missing_dir), Some(&ps_profile))
        .expect_err("non-existent explicit cwd must not silently fall back to process cwd");
    assert!(err.contains("不存在"));

    let missing_none_err = plan_direct_shell_command("Get-Location", None, Some(&ps_profile))
        .expect_err("missing cwd on Windows shell must fail explicitly instead of falling back");
    assert!(missing_none_err.contains("未识别到当前终端的有效工作目录"));

    // 3. Git Bash sets `CHERE_INVOKING=1` so `/etc/profile` does NOT `cd $HOME`
    let git_bash = ShellProfile {
        id: "git-bash".to_string(),
        name: "Git Bash".to_string(),
        program: "bash.exe".to_string(),
        args: Vec::new(),
        env: Vec::new(),
    };
    let bash_plan =
        plan_direct_shell_command("pwd", Some(&target_dir), Some(&git_bash)).unwrap();
    assert!(
        bash_plan
            .env
            .iter()
            .any(|(k, v)| k == "CHERE_INVOKING" && v == "1"),
        "Git Bash direct command must set CHERE_INVOKING=1, got: {:?}",
        bash_plan.env
    );
    assert_eq!(bash_plan.host_cwd.as_deref(), Some(target_dir.as_path()));

    // 4. WSL passes `--cd <win_path>` for Windows paths, `cd -- '<escaped>' &&` for Linux paths,
    //    and `--cd ~` when CWD is unknown.
    let wsl = ShellProfile {
        id: "wsl-ubuntu".to_string(),
        name: "WSL (Ubuntu)".to_string(),
        program: "wsl.exe".to_string(),
        args: vec!["-d".to_string(), "Ubuntu".to_string()],
        env: Vec::new(),
    };
    let wsl_win = plan_direct_shell_command("pwd", Some(&target_dir), Some(&wsl)).unwrap();
    let cd_idx = wsl_win
        .args
        .iter()
        .position(|a| a == "--cd")
        .expect("WSL Windows cwd must pass --cd");
    assert_eq!(wsl_win.args[cd_idx + 1], target_dir.to_string_lossy());
    assert_eq!(wsl_win.host_cwd.as_deref(), Some(target_dir.as_path()));

    let wsl_linux =
        plan_direct_shell_command("pwd", Some(Path::new("/home/alice/my 'proj'")), Some(&wsl))
            .unwrap();
    assert_eq!(wsl_linux.host_cwd, None);
    assert_eq!(
        wsl_linux.executed_cwd.as_deref(),
        Some("/home/alice/my 'proj'")
    );
    assert!(
        wsl_linux
            .args
            .last()
            .is_some_and(|cmd| cmd.contains("cd -- '/home/alice/my '\"'\"'proj'\"'\"'' && pwd")),
        "unexpected WSL Linux command args: {:?}",
        wsl_linux.args
    );

    let wsl_none = plan_direct_shell_command("pwd", None, Some(&wsl)).unwrap();
    assert!(wsl_none.args.windows(2).any(|w| w == ["--cd", "~"]));
}

#[test]
fn dual_agent_mode_physically_isolates_readonly_tools_caps_steps_and_persists() {
    use wmux_app::ai::{
        MAX_DIAGNOSE_AGENT_STEPS, MAX_EXECUTE_AGENT_STEPS, MAX_FULL_AUTO_AGENT_STEPS,
        build_agent_system_prompt_for_mode,
    };
    use wmux_app::ai_tools::{is_readonly_tool_name, readonly_tool_definitions};
    use wmux_app::config::{AiAgentMode, AiConfig, AppConfig};

    // 1. Default mode is Diagnose; step budgets permanently capped at 2 / 6 (no more 20-step loops).
    assert_eq!(AiConfig::default().agent_mode, AiAgentMode::Diagnose);
    assert_eq!(MAX_DIAGNOSE_AGENT_STEPS, 2);
    assert_eq!(MAX_EXECUTE_AGENT_STEPS, 6);
    assert_eq!(MAX_FULL_AUTO_AGENT_STEPS, 6);

    // 2. Diagnose tool list physically strips all execution/write/process-control tools.
    let ro = readonly_tool_definitions();
    assert_eq!(ro.len(), 7);
    for def in &ro {
        let name = def["function"]["name"].as_str().unwrap();
        assert!(
            is_readonly_tool_name(name),
            "unexpected non-readonly tool in diagnose schema: {name}"
        );
    }
    for forbidden in [
        "run_command",
        "edit_file",
        "write_file",
        "split_pane",
        "stop_process",
        "restart_block",
        "open_editor",
    ] {
        assert!(!is_readonly_tool_name(forbidden));
        assert!(
            !ro.iter()
                .any(|d| d["function"]["name"].as_str() == Some(forbidden)),
            "forbidden tool leaked into readonly schema: {forbidden}"
        );
    }

    // 3. Mode-specific system prompts enforce 0-step direct answers & remove open_editor leftovers.
    let diag_prompt =
        build_agent_system_prompt_for_mode(AiAgentMode::Diagnose, "PowerShell", Some(r"D:\"), "#1");
    assert!(diag_prompt.contains("诊断 / 问答"));
    assert!(diag_prompt.contains("不要调用任何工具"));
    assert!(!diag_prompt.contains("open_editor"));

    let exec_prompt =
        build_agent_system_prompt_for_mode(AiAgentMode::Execute, "PowerShell", Some(r"D:\"), "#1");
    assert!(exec_prompt.contains("动手执行"));
    assert!(exec_prompt.contains("6 步"));
    assert!(!exec_prompt.contains("open_editor"));

    // 4. Config round-trip persists `agent_mode` cleanly and defaults legacy configs to Diagnose.
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let mut ai = AiConfig::default();
    ai.agent_mode = AiAgentMode::Execute;
    AppConfig::save_ai_config_at(&cfg_path, &ai).unwrap();
    let loaded = AppConfig::from_toml(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(loaded.ai.agent_mode, AiAgentMode::Execute);

    let legacy = AppConfig::from_toml("[ai]\nenabled = true\nmodel = \"test\"\n").unwrap();
    assert_eq!(legacy.ai.agent_mode, AiAgentMode::Diagnose);
}
