use crate::config::AiConfig;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use wmux_protocol::model::{AgentStatus, TerminalCell};

/// Maximum response payload read from an AI HTTP endpoint (2 MiB) to guard against unbounded reads.
const MAX_AI_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Safe,
    Caution,
    Destructive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSuggestion {
    pub intent: String,
    pub command: Option<String>,
    pub explanation: String,
    pub risk: RiskLevel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputRoute {
    /// Standard shell command entered inside Agent mode; forward straight to PTY.
    DirectShellCommand(String),
    /// Natural language description (or `Shift+Enter` forced AI query).
    AiIntentQuery(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedTerminalError {
    pub summary_line: String,
    pub context_snippet: String,
}

#[derive(Debug, Clone)]
pub struct AiQueryContext {
    pub shell_name: String,
    pub cwd: Option<String>,
    pub terminal_snippet: String,
    pub user_prompt: String,
    pub is_error_diagnosis: bool,
}

pub const AI_PROVIDER_PRESETS: &[(&str, &str, &str)] = &[
    (
        "阿里云百炼 (Qwen)",
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "qwen-plus",
    ),
    ("DeepSeek", "https://api.deepseek.com/v1", "deepseek-chat"),
    ("OpenAI", "https://api.openai.com/v1", "gpt-4o-mini"),
    ("本地 Ollama", "http://localhost:11434/v1", "qwen2.5-coder:7b"),
];

const KNOWN_SHELL_COMMANDS: &[&str] = &[
    "cd", "ls", "dir", "pwd", "cls", "clear", "echo", "cat", "type", "more", "less", "head",
    "tail", "mkdir", "md", "rmdir", "rd", "rm", "del", "cp", "copy", "mv", "move", "touch",
    "ni", "gi", "gci", " sl ", "set-location", "get-childitem", "get-content", "get-process",
    "stop-process", "select-string", "where", "which", "whoami", "hostname", "ipconfig",
    "ifconfig", "ping", "tracert", "netstat", "nslookup", "curl", "wget", "ssh", "scp", "sftp",
    "tar", "zip", "unzip", "git", "gh", "cargo", "rustc", "rustup", "npm", "npx", "pnpm", "yarn",
    "bun", "node", "deno", "python", "python3", "py", "pip", "pip3", "uv", "conda", "poetry",
    "go", "gofmt", "java", "javac", "mvn", "gradle", "dotnet", "cmake", "make", "ninja", "gcc",
    "clang", "cl", "docker", "docker-compose", "kubectl", "helm", "terraform", "ansible", "az",
    "aws", "gcloud", "aliyun", "vi", "vim", "nvim", "nano", "code", "notepad", "explorer",
    "start", "tasklist", "taskkill", "ps", "top", "htop", "df", "du", "free", "uname", "chmod",
    "chown", "sudo", "apt", "apt-get", "yum", "dnf", "pacman", "brew", "winget", "scoop", "choco",
    "wmux", "tmux", "wsl", "powershell", "pwsh", "cmd", "bash", "sh", "zsh", "exit",
];

/// Classifies an input line in `Agent` mode into either a direct shell command or an AI intent query,
/// matching Alibaba Cloud ECS Workbench AI Terminal behavior.
pub fn classify_agent_input(raw: &str, force_ai: bool) -> Option<InputRoute> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if force_ai {
        return Some(InputRoute::AiIntentQuery(trimmed.to_string()));
    }
    if let Some(stripped) = trimmed
        .strip_prefix("# ")
        .or_else(|| trimmed.strip_prefix('?'))
        .or_else(|| trimmed.strip_prefix('？'))
        .or_else(|| trimmed.strip_prefix("@ai "))
    {
        let q = stripped.trim();
        if !q.is_empty() {
            return Some(InputRoute::AiIntentQuery(q.to_string()));
        }
    }

    // Any CJK natural language characters (unless inside quotes of an `echo`/`git commit` command)
    let first_token = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_known_cmd = KNOWN_SHELL_COMMANDS.contains(&first_token.as_str())
        || first_token.starts_with("./")
        || first_token.starts_with(".\\")
        || first_token.starts_with("~/")
        || first_token.starts_with('$')
        || first_token.ends_with(".exe")
        || first_token.ends_with(".ps1")
        || first_token.ends_with(".cmd")
        || first_token.ends_with(".bat")
        || first_token.ends_with(".sh")
        || (first_token.len() == 2 && first_token.ends_with(':'));

    let has_cjk = trimmed.chars().any(is_cjk_char);
    if has_cjk && !is_known_cmd {
        return Some(InputRoute::AiIntentQuery(trimmed.to_string()));
    }
    if trimmed.ends_with('?') || trimmed.ends_with('？') {
        return Some(InputRoute::AiIntentQuery(trimmed.to_string()));
    }
    if is_known_cmd {
        return Some(InputRoute::DirectShellCommand(trimmed.to_string()));
    }

    // Shell syntax operators (`|`, `&&`, `>`, `;`, `=`) without natural language prose -> shell
    if !has_cjk
        && (trimmed.contains('|')
            || trimmed.contains("&&")
            || trimmed.contains(">>")
            || trimmed.contains(" --"))
    {
        return Some(InputRoute::DirectShellCommand(trimmed.to_string()));
    }

    // Otherwise treat multi-word natural language or unknown prose as AI intent query!
    Some(InputRoute::AiIntentQuery(trimmed.to_string()))
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x3000..=0x303F
            | 0xFF00..=0xFFEF
    )
}

/// Evaluates intrinsic command risk regardless of what the LLM reported so destructive commands
/// are always flagged for explicit user caution.
pub fn assess_command_risk(command: &str, model_reported: RiskLevel) -> RiskLevel {
    let lower = command.to_ascii_lowercase();
    let destructive_patterns = [
        "rm -rf",
        "rm -fr",
        "remove-item ",
        "del /s",
        "del /f",
        "rd /s",
        "rmdir /s",
        "format ",
        "format-volume",
        "clear-disk",
        "stop-computer",
        "restart-computer",
        "shutdown ",
        "git reset --hard",
        "git clean -fd",
        "git push --force",
        "git push -f",
        "drop table",
        "drop database",
        "truncate table",
        "mkfs",
        "dd if=",
    ];
    if destructive_patterns.iter().any(|p| lower.contains(p)) {
        return RiskLevel::Destructive;
    }
    let caution_patterns = [
        "taskkill",
        "stop-process",
        "kill -9",
        "pkill",
        "chmod -r",
        "chown -r",
        "reg delete",
        "sc delete",
    ];
    if caution_patterns.iter().any(|p| lower.contains(p)) && model_reported == RiskLevel::Safe {
        return RiskLevel::Caution;
    }
    model_reported
}

/// Redacts any occurrence of a secret key from logs or user-facing error messages.
pub fn redact_secret(message: &str, secret: Option<&str>) -> String {
    let Some(sec) = secret.map(str::trim).filter(|s| s.len() >= 4) else {
        return message.to_string();
    };
    message.replace(sec, "[REDACTED]")
}

/// Extracts plain visible lines from a terminal screen snapshot for AI context and error detection.
pub fn extract_screen_text(rows_data: &[Vec<TerminalCell>], max_lines: usize) -> String {
    let mut lines: Vec<String> = rows_data
        .iter()
        .map(|row| {
            let mut s = String::with_capacity(row.len());
            for cell in row {
                if cell.flags.wide_spacer {
                    continue;
                }
                let ch = if cell.ch == '\0' { ' ' } else { cell.ch };
                s.push(ch);
            }
            s.trim_end().to_string()
        })
        .collect();

    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.len() > max_lines {
        let start = lines.len() - max_lines;
        lines.drain(..start);
    }
    lines.join("\n")
}

/// Scans recent visible terminal output for command errors (matching the `💡` indicator in
/// Alibaba Cloud ECS Workbench terminal).
pub fn detect_terminal_error(
    rows_data: &[Vec<TerminalCell>],
    agent_status: AgentStatus,
) -> Option<DetectedTerminalError> {
    let text = extract_screen_text(rows_data, 20);
    if text.trim().is_empty() {
        return None;
    }
    let non_empty: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }

    // Inspect the last few lines above the current idle prompt.
    let error_markers = [
        "CommandNotFoundException",
        "无法将“",
        "is not recognized as the name of a cmdlet",
        "is not recognized as an internal or external command",
        "不是内部或外部命令",
        "command not found",
        "Command '",
        "invalid option",
        "unrecognized option",
        "No such file or directory",
        "Permission denied",
        "ParserError",
        "ParameterBindingException",
        "error[E",
        "fatal:",
        "npm ERR!",
        "Traceback (most recent call last)",
    ];

    let tail_window = if non_empty.len() > 8 {
        &non_empty[non_empty.len() - 8..]
    } else {
        &non_empty[..]
    };

    for line in tail_window.iter().rev() {
        if error_markers.iter().any(|m| line.contains(m)) {
            let summary: String = line.chars().take(64).collect();
            return Some(DetectedTerminalError {
                summary_line: summary,
                context_snippet: text,
            });
        }
    }

    if agent_status == AgentStatus::Error
        && let Some(last) = tail_window.last()
    {
        let summary: String = last.chars().take(64).collect();
        return Some(DetectedTerminalError {
            summary_line: summary,
            context_snippet: text,
        });
    }

    None
}

/// Parses an LLM reply (either structured JSON or fenced Markdown fallback) into an `AiSuggestion`.
pub fn parse_ai_suggestion(raw: &str) -> AiSuggestion {
    let trimmed = raw.trim();
    let json_candidate = strip_markdown_code_fence(trimmed);

    #[derive(Deserialize)]
    struct RawJsonSuggestion {
        #[serde(default)]
        intent: String,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        explanation: String,
        #[serde(default)]
        risk: Option<String>,
    }

    let parsed_json = serde_json::from_str::<RawJsonSuggestion>(json_candidate).or_else(|_| {
        if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
            && end > start
        {
            serde_json::from_str::<RawJsonSuggestion>(&trimmed[start..=end])
        } else {
            Err(serde_json::Error::io(std::io::Error::other("no json")))
        }
    });

    if let Ok(parsed) = parsed_json {
        let cmd = parsed
            .command
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
        let model_risk = match parsed.risk.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("destructive" | "high" | "danger") => RiskLevel::Destructive,
            Some("caution" | "medium" | "warning") => RiskLevel::Caution,
            _ => RiskLevel::Safe,
        };
        let risk = match &cmd {
            Some(c) => assess_command_risk(c, model_risk),
            None => model_risk,
        };
        let intent = if parsed.intent.trim().is_empty() {
            "AI 命令建议".to_string()
        } else {
            parsed.intent.trim().to_string()
        };
        let explanation = if parsed.explanation.trim().is_empty() {
            intent.clone()
        } else {
            parsed.explanation.trim().to_string()
        };
        return AiSuggestion {
            intent,
            command: cmd,
            explanation,
            risk,
        };
    }

    // Fallback: extract first fenced code block if model answered in plain Markdown.
    let extracted_cmd = extract_first_fenced_block(trimmed);
    let risk = match &extracted_cmd {
        Some(c) => assess_command_risk(c, RiskLevel::Safe),
        None => RiskLevel::Safe,
    };
    AiSuggestion {
        intent: "AI 终端建议".to_string(),
        command: extracted_cmd,
        explanation: trimmed.to_string(),
        risk,
    }
}

fn strip_markdown_code_fence(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("```") {
        let after_lang = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or(rest);
        if let Some(end) = after_lang.rfind("```") {
            return after_lang[..end].trim();
        }
    }
    s
}

fn extract_first_fenced_block(s: &str) -> Option<String> {
    let start = s.find("```")?;
    let after_ticks = &s[start + 3..];
    let body_start = after_ticks.find('\n')? + 1;
    let body = &after_ticks[body_start..];
    let end = body.find("```")?;
    let cmd = body[..end].trim();
    if cmd.is_empty() {
        None
    } else {
        Some(cmd.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpEndpoint {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_chat_completions_endpoint(base_url: &str) -> Result<ParsedHttpEndpoint> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let (https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("AI base_url must start with https:// or http://");
    };

    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        bail!("AI base_url is missing host");
    }

    let (host, port) = if authority.starts_with('[') {
        // IPv6 literal `[::1]:11434`
        if let Some(close) = authority.find(']') {
            let h = &authority[1..close];
            let after = &authority[close + 1..];
            let p = if let Some(port_str) = after.strip_prefix(':') {
                port_str.parse::<u16>()?
            } else if https {
                443
            } else {
                80
            };
            (h.to_string(), p)
        } else {
            bail!("invalid IPv6 host in AI base_url");
        }
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        (h.to_string(), port_str.parse::<u16>()?)
    } else {
        (authority.to_string(), if https { 443 } else { 80 })
    };

    let normalized_path = if base_path.ends_with("/chat/completions") {
        base_path.to_string()
    } else if base_path.is_empty() {
        "/v1/chat/completions".to_string()
    } else {
        format!("{}/chat/completions", base_path.trim_end_matches('/'))
    };

    Ok(ParsedHttpEndpoint {
        https,
        host,
        port,
        path: normalized_path,
    })
}

pub fn build_ai_messages(ctx: &AiQueryContext) -> (String, String) {
    let system_prompt = concat!(
        "你是内置于 Windows 原生终端工作台 wmux 的 AI 终端意图助手（体验对标阿里云 ECS AI 终端）。\n",
        "请根据用户的操作系统（Windows）、当前 Shell 类型、当前工作目录与近期终端屏幕上下文，理解用户意图并给出准确、可直接运行的命令建议。\n",
        "严格仅输出一个 JSON 对象（不要输出额外 Markdown 代码块包裹），字段格式如下：\n",
        "{\n",
        "  \"intent\": \"一句话概括识别出的意图或报错根因（中文，精炼）\",\n",
        "  \"command\": \"适配当前 Shell 的单行或多行可执行命令；若仅需文字解答无需执行命令则为 null\",\n",
        "  \"explanation\": \"简明命令参数说明或修复建议（中文，不超过 2 句话）\",\n",
        "  \"risk\": \"safe | caution | destructive\"\n",
        "}\n",
        "注意：若当前 Shell 是 PowerShell，请优先生成原生 PowerShell 语法（避免不兼容 CMD/Bash 专属连接符）；若终端上下文处于远程 Linux SSH 或 WSL，请生成对应 Linux Shell 命令。"
    )
    .to_string();

    let cwd_str = ctx.cwd.as_deref().unwrap_or("(unknown)");
    let mode_desc = if ctx.is_error_diagnosis {
        "【任务类型】诊断以下终端报错原因，并给出修正后的可执行命令"
    } else {
        "【任务类型】分析用户需求，生成建议命令与简要说明"
    };
    let user_prompt = format!(
        "{mode_desc}\n【本地 Shell】{}\n【当前目录】{cwd_str}\n【近期终端屏幕上下文】\n{}\n\n【用户输入】\n{}",
        ctx.shell_name,
        if ctx.terminal_snippet.trim().is_empty() {
            "(空)"
        } else {
            ctx.terminal_snippet.as_str()
        },
        ctx.user_prompt
    );
    (system_prompt, user_prompt)
}

/// Executes a synchronous OpenAI-compatible Chat Completions call via Windows native `winhttp.dll`
/// (run inside a background worker thread so GUI rendering never blocks).
pub fn query_ai_blocking(config: &AiConfig, ctx: &AiQueryContext) -> Result<AiSuggestion> {
    let api_key = config.resolve_api_key();
    if api_key.is_none() && !config.is_local_endpoint() {
        bail!("尚未配置 AI API Key，请点击「AI 设置」填写 API Key 或配置本地 Ollama 地址");
    }
    let endpoint = parse_chat_completions_endpoint(&config.base_url)?;
    let (system_msg, user_msg) = build_ai_messages(ctx);

    let req_body = serde_json::json!({
        "model": config.model.trim(),
        "temperature": 0.2,
        "messages": [
            { "role": "system", "content": system_msg },
            { "role": "user", "content": user_msg }
        ]
    });
    let body_bytes = serde_json::to_vec(&req_body)?;

    let raw_resp = match send_http_post_json(&endpoint, api_key.as_deref(), &body_bytes) {
        Ok(resp) => resp,
        Err(err) => {
            let safe_msg = redact_secret(&format!("{err:#}"), api_key.as_deref());
            bail!("{safe_msg}");
        }
    };

    #[derive(Deserialize)]
    struct ChatCompletionChoice {
        message: ChatCompletionMessage,
    }
    #[derive(Deserialize)]
    struct ChatCompletionMessage {
        content: Option<String>,
    }
    #[derive(Deserialize)]
    struct ChatCompletionResponse {
        #[serde(default)]
        choices: Vec<ChatCompletionChoice>,
    }

    let parsed: ChatCompletionResponse = serde_json::from_slice(&raw_resp).map_err(|e| {
        let snippet = String::from_utf8_lossy(&raw_resp);
        let preview: String = snippet.chars().take(180).collect();
        anyhow::anyhow!(
            "解析 AI 响应 JSON 失败 ({e}): {}",
            redact_secret(&preview, api_key.as_deref())
        )
    })?;

    let content = parsed
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .unwrap_or_default();
    if content.trim().is_empty() {
        bail!("AI 返回内容为空");
    }
    Ok(parse_ai_suggestion(&content))
}

#[cfg(windows)]
fn send_http_post_json(
    endpoint: &ParsedHttpEndpoint,
    api_key: Option<&str>,
    body: &[u8],
) -> Result<Vec<u8>> {
    type HInternet = *mut core::ffi::c_void;
    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    #[link(name = "winhttp")]
    unsafe extern "system" {
        fn WinHttpOpen(
            psz_agent_w: *const u16,
            dw_access_type: u32,
            psz_proxy_w: *const u16,
            psz_proxy_bypass_w: *const u16,
            dw_flags: u32,
        ) -> HInternet;
        fn WinHttpSetTimeouts(
            h_internet: HInternet,
            n_resolve_timeout: i32,
            n_connect_timeout: i32,
            n_send_timeout: i32,
            n_receive_timeout: i32,
        ) -> i32;
        fn WinHttpConnect(
            h_session: HInternet,
            pswz_server_name: *const u16,
            n_server_port: u16,
            dw_reserved: u32,
        ) -> HInternet;
        fn WinHttpOpenRequest(
            h_connect: HInternet,
            pwsz_verb: *const u16,
            pwsz_object_name: *const u16,
            pwsz_version: *const u16,
            pwsz_referrer: *const u16,
            ppwsz_accept_types: *const *const u16,
            dw_flags: u32,
        ) -> HInternet;
        fn WinHttpSendRequest(
            h_request: HInternet,
            lpsz_headers: *const u16,
            dw_headers_length: u32,
            lp_optional: *const core::ffi::c_void,
            dw_optional_length: u32,
            dw_total_length: u32,
            dw_context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(h_request: HInternet, lp_reserved: *mut core::ffi::c_void) -> i32;
        fn WinHttpQueryHeaders(
            h_request: HInternet,
            dw_info_level: u32,
            pwsz_name: *const u16,
            lp_buffer: *mut core::ffi::c_void,
            lpdw_buffer_length: *mut u32,
            lpdw_index: *mut u32,
        ) -> i32;
        fn WinHttpReadData(
            h_request: HInternet,
            lp_buffer: *mut core::ffi::c_void,
            dw_number_of_bytes_to_read: u32,
            lpdw_number_of_bytes_read: *mut u32,
        ) -> i32;
        fn WinHttpCloseHandle(h_internet: HInternet) -> i32;
    }

    struct HandleGuard(HInternet);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn wide_null(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        v
    }

    let agent = wide_null("wmux/0.2");
    let session = HandleGuard(unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            core::ptr::null(),
            core::ptr::null(),
            0,
        )
    });
    if session.0.is_null() {
        bail!("WinHttpOpen failed");
    }
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 8_000, 10_000, 15_000, 35_000);
    }

    let host_w = wide_null(&endpoint.host);
    let connect = HandleGuard(unsafe {
        WinHttpConnect(session.0, host_w.as_ptr(), endpoint.port, 0)
    });
    if connect.0.is_null() {
        bail!("无法连接 AI 服务主机 {}:{}", endpoint.host, endpoint.port);
    }

    let verb_w = wide_null("POST");
    let path_w = wide_null(&endpoint.path);
    let flags = if endpoint.https { WINHTTP_FLAG_SECURE } else { 0 };
    let request = HandleGuard(unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            flags,
        )
    });
    if request.0.is_null() {
        bail!("WinHttpOpenRequest failed");
    }

    let mut headers = String::from("Content-Type: application/json\r\nAccept: application/json\r\n");
    if let Some(key) = api_key
        && !key.trim().is_empty()
    {
        headers.push_str(&format!("Authorization: Bearer {}\r\n", key.trim()));
    }
    let headers_w = wide_null(&headers);
    let headers_len = (headers_w.len() - 1) as u32;

    let sent = unsafe {
        WinHttpSendRequest(
            request.0,
            headers_w.as_ptr(),
            headers_len,
            body.as_ptr() as *const core::ffi::c_void,
            body.len() as u32,
            body.len() as u32,
            0,
        )
    };
    if sent == 0 {
        bail!(
            "请求 AI 接口失败（{}:{}{}），请检查网络或 base_url 配置",
            endpoint.host,
            endpoint.port,
            endpoint.path
        );
    }

    if unsafe { WinHttpReceiveResponse(request.0, core::ptr::null_mut()) } == 0 {
        bail!("等待 AI 接口响应超时或连接中断");
    }

    let mut status_code: u32 = 0;
    let mut status_len = core::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            core::ptr::null(),
            &mut status_code as *mut u32 as *mut core::ffi::c_void,
            &mut status_len,
            core::ptr::null_mut(),
        );
    }

    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let mut read_bytes: u32 = 0;
        let ok = unsafe {
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr() as *mut core::ffi::c_void,
                chunk.len() as u32,
                &mut read_bytes,
            )
        };
        if ok == 0 {
            bail!("读取 AI 响应流失败");
        }
        if read_bytes == 0 {
            break;
        }
        if out.len() + (read_bytes as usize) > MAX_AI_RESPONSE_BYTES {
            bail!("AI 响应体超过 2 MiB 安全上限");
        }
        out.extend_from_slice(&chunk[..read_bytes as usize]);
    }

    if !(200..300).contains(&status_code) {
        let err_preview: String = String::from_utf8_lossy(&out).chars().take(240).collect();
        bail!(
            "AI 接口返回 HTTP {status_code}: {}",
            redact_secret(&err_preview, api_key)
        );
    }

    Ok(out)
}

#[cfg(not(windows))]
fn send_http_post_json(
    _endpoint: &ParsedHttpEndpoint,
    _api_key: Option<&str>,
    _body: &[u8],
) -> Result<Vec<u8>> {
    bail!("WinHTTP transport is only supported on Windows")
}
