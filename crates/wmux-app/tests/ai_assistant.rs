use std::io::{Read, Write};
use std::net::TcpListener;
use tempfile::TempDir;
use wmux_app::ai::{
    AiQueryContext, InputRoute, RiskLevel, assess_command_risk, classify_agent_input,
    detect_terminal_error, parse_ai_suggestion, parse_chat_completions_endpoint,
    query_ai_blocking, redact_secret,
};
use wmux_app::config::{AiConfig, AppAction, AppConfig, KeyStroke, KeymapRouter, Modifiers};
use wmux_protocol::model::{AgentStatus, CellFlags, Rgb, TerminalCell};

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
        classify_agent_input("find process using port 8080", false),
        Some(InputRoute::AiIntentQuery(
            "find process using port 8080".to_string()
        ))
    );

    // Shift+Enter (`force_ai = true`) forces AI even for a known shell command!
    assert_eq!(
        classify_agent_input("df -h", true),
        Some(InputRoute::AiIntentQuery("df -h".to_string()))
    );
}

#[test]
fn parses_json_and_markdown_ai_suggestions_and_flags_destructive_commands() {
    let json_reply = r#"```json
{
  "intent": "查看当前目录所有文件（含隐藏文件）",
  "command": "Get-ChildItem -Force",
  "explanation": "列出当前目录下包括隐藏项在内的全部文件与子目录。",
  "risk": "safe"
}
```"#;
    let sug = parse_ai_suggestion(json_reply);
    assert_eq!(sug.intent, "查看当前目录所有文件（含隐藏文件）");
    assert_eq!(sug.command.as_deref(), Some("Get-ChildItem -Force"));
    assert_eq!(sug.risk, RiskLevel::Safe);

    // Even if model claims "safe", destructive commands are upgraded to Destructive.
    assert_eq!(
        assess_command_risk("rm -rf /var/tmp/build", RiskLevel::Safe),
        RiskLevel::Destructive
    );
    assert_eq!(
        assess_command_risk("git reset --hard HEAD~1", RiskLevel::Safe),
        RiskLevel::Destructive
    );
}

#[test]
fn detects_terminal_command_errors_for_lightbulb_diagnosis() {
    let screen = vec![
        make_row("root@ecs:~# lss", 60),
        make_row("Command 'lss' not found, but there are 18 similar ones.", 60),
        make_row("root@ecs:~# ", 60),
    ];
    let det = detect_terminal_error(&screen, AgentStatus::Idle).expect("should detect lss error");
    assert!(det.summary_line.contains("Command 'lss' not found"));

    let ps_screen = vec![
        make_row("PS D:\\repo> gti status", 60),
        make_row("gti : 无法将“gti”项识别为 cmdlet、函数、脚本文件或可运行程序的名称。", 60),
    ];
    let ps_det =
        detect_terminal_error(&ps_screen, AgentStatus::Idle).expect("should detect PS error");
    assert!(ps_det.summary_line.contains("无法将"));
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

    let ollama = parse_chat_completions_endpoint("http://localhost:11434/v1").unwrap();
    assert!(!ollama.https);
    assert_eq!(ollama.host, "localhost");
    assert_eq!(ollama.port, 11434);
    assert_eq!(ollama.path, "/v1/chat/completions");

    let redacted = redact_secret("HTTP 401 invalid token sk-secret-987654", Some("sk-secret-987654"));
    assert!(!redacted.contains("sk-secret-987654"));
    assert!(redacted.contains("[REDACTED]"));

    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let ai = AiConfig {
        enabled: true,
        base_url: "https://api.deepseek.com/v1".to_string(),
        model: "deepseek-chat".to_string(),
        api_key: "sk-test-key-12345678".to_string(),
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
}

#[cfg(windows)]
#[test]
fn winhttp_client_queries_local_openai_compatible_server_end_to_end() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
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

    let cfg = AiConfig {
        enabled: true,
        base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
        api_key: String::new(),
        model: "local-test-model".to_string(),
    };
    let ctx = AiQueryContext {
        shell_name: "PowerShell".to_string(),
        cwd: Some("E:\\repo".to_string()),
        terminal_snippet: "PS E:\\repo>".to_string(),
        user_prompt: "查看当前目录文件".to_string(),
        is_error_diagnosis: false,
    };

    let suggestion = query_ai_blocking(&cfg, &ctx).unwrap();
    server.join().unwrap();
    assert_eq!(suggestion.intent, "列出目录文件");
    assert_eq!(suggestion.command.as_deref(), Some("Get-ChildItem"));
    assert_eq!(suggestion.risk, RiskLevel::Safe);
}
