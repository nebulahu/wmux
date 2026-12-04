use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use tempfile::TempDir;
use wmux_app::ai::{
    AiQueryContext, AiStreamEvent, ChatMessage, ChatRole, InputRoute, MarkdownSegment, RiskLevel,
    SseStreamParser, ToolCall, assess_command_risk, classify_agent_input,
    classify_shell_command_risk, detect_terminal_error, parse_ai_suggestion,
    parse_chat_completions_endpoint, prune_conversation_messages, query_ai_blocking, redact_secret,
    split_markdown_segments, stream_ai_chat, truncate_tool_output,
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

    let sug = parse_ai_suggestion(
        r#"{"intent":"查看文件","command":"Get-ChildItem","explanation":"列出文件","risk":"safe"}"#,
    );
    assert_eq!(sug.command.as_deref(), Some("Get-ChildItem"));

    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let ai = AiConfig {
        enabled: true,
        base_url: "https://api.deepseek.com/v1".to_string(),
        model: "deepseek-chat".to_string(),
        api_key: "sk-test-key-12345678".to_string(),
        auto_approve_safe: false,
        sidebar_width: 420,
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
    assert_eq!(builtin_tool_definitions().len(), 9);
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

    // 2. Keep legacy `query_ai_blocking` regression check passing as well.
    let listener_legacy = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_legacy = listener_legacy.local_addr().unwrap();
    let server_legacy = std::thread::spawn(move || {
        let (mut stream, _) = listener_legacy.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "content": "{\"intent\":\"列出目录文件\",\"command\":\"Get-ChildItem\",\"explanation\":\"列出当前目录内容\",\"risk\":\"safe\"}"
                }
            }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let cfg_legacy = AiConfig {
        base_url: format!("http://127.0.0.1:{}/v1", addr_legacy.port()),
        ..cfg
    };
    let ctx = AiQueryContext {
        shell_name: "PowerShell".to_string(),
        cwd: Some("E:\\repo".to_string()),
        terminal_snippet: "PS E:\\repo>".to_string(),
        user_prompt: "查看当前目录文件".to_string(),
        is_error_diagnosis: false,
    };
    let suggestion = query_ai_blocking(&cfg_legacy, &ctx).unwrap();
    server_legacy.join().unwrap();
    assert_eq!(suggestion.command.as_deref(), Some("Get-ChildItem"));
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

    let daemon_exe = repo_root.join("target").join("debug").join("wmuxd.exe");
    assert!(
        daemon_exe.exists(),
        "build wmuxd first: {}",
        daemon_exe.display()
    );

    let mut daemon_proc = std::process::Command::new(&daemon_exe)
        .env("WMUX_PIPE", &pipe)
        .env("WMUX_SNAPSHOT_PATH", &snap_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn live test wmuxd");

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
