use crate::config::AiConfig;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use wmux_protocol::model::{AgentStatus, TerminalCell};

/// Maximum response payload read from a non-streaming AI HTTP endpoint (2 MiB).
const MAX_AI_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum response stream read from a streaming SSE AI endpoint (4 MiB).
const MAX_AI_STREAM_BYTES: usize = 4 * 1024 * 1024;

pub const MAX_AUTO_AGENT_STEPS: usize = 10;
pub const MAX_CONVERSATION_TURNS: usize = 20;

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
    /// Standard shell command; forward straight to PTY.
    DirectShellCommand(String),
    /// Natural language description (or forced AI query).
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(default)]
    pub reasoning: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn assistant(
        content: impl Into<String>,
        reasoning: impl Into<String>,
        tool_calls: Vec<ToolCall>,
    ) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            reasoning: reasoning.into(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn tool(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiStreamEvent {
    Notice(String),
    ReasoningDelta(String),
    ContentDelta(String),
    ToolCallStarted { index: usize, name: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssistantTurnOutput {
    pub content: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub tools_downgraded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownSegment {
    Prose(String),
    CodeBlock { language: String, code: String },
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

/// Classifies an input line into either a direct shell command or an AI intent query.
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

    if !has_cjk
        && (trimmed.contains('|')
            || trimmed.contains("&&")
            || trimmed.contains(">>")
            || trimmed.contains(" --"))
    {
        return Some(InputRoute::DirectShellCommand(trimmed.to_string()));
    }

    Some(InputRoute::AiIntentQuery(trimmed.to_string()))
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F | 0xFF00..=0xFFEF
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

/// Strict allowlist-based classifier for autonomous tool execution (`run_command`).
/// Only verified read-only inspection commands without file redirection return `RiskLevel::Safe`;
/// mutating or unrecognized commands return `Caution` or `Destructive`.
pub fn classify_shell_command_risk(command: &str) -> RiskLevel {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return RiskLevel::Caution;
    }
    if assess_command_risk(trimmed, RiskLevel::Safe) == RiskLevel::Destructive {
        return RiskLevel::Destructive;
    }

    let lower = trimmed.to_ascii_lowercase();
    // Output redirection or PowerShell write cmdlets always require user confirmation.
    let write_redirects = [
        ">",
        "out-file",
        "set-content",
        "add-content",
        "tee-object",
        "new-item",
        "copy-item",
        "move-item",
        "rename-item",
        "clear-content",
        "invoke-webrequest",
        "invoke-restmethod",
        "start-process",
    ];
    if write_redirects.iter().any(|w| lower.contains(w)) {
        return RiskLevel::Caution;
    }

    // Split compound pipelines/chains and verify every segment is read-only.
    let segments: Vec<&str> = trimmed
        .split(['|', ';', '\n', '\r'])
        .flat_map(|s| s.split("&&"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    if segments.is_empty() {
        return RiskLevel::Caution;
    }

    for seg in segments {
        if !is_readonly_command_segment(seg) {
            return RiskLevel::Caution;
        }
    }

    RiskLevel::Safe
}

fn is_readonly_command_segment(seg: &str) -> bool {
    let tokens: Vec<&str> = seg.split_whitespace().collect();
    let Some(&first) = tokens.first() else {
        return false;
    };
    let cmd = first.to_ascii_lowercase();

    const PURE_READONLY_CMDS: &[&str] = &[
        "pwd",
        "get-location",
        "gl",
        "ls",
        "dir",
        "get-childitem",
        "gci",
        "cat",
        "type",
        "get-content",
        "gc",
        "head",
        "tail",
        "more",
        "where",
        "where.exe",
        "which",
        "get-command",
        "gcm",
        "select-string",
        "sls",
        "select-object",
        "select",
        "where-object",
        "measure-object",
        "sort-object",
        "format-table",
        "ft",
        "format-list",
        "fl",
        "findstr",
        "grep",
        "rg",
        "echo",
        "write-output",
        "whoami",
        "hostname",
        "uname",
        "ver",
        "systeminfo",
        "ipconfig",
        "ifconfig",
        "netstat",
        "get-nettcpconnection",
        "ping",
        "nslookup",
        "ps",
        "get-process",
        "gps",
        "tasklist",
        "df",
        "du",
        "free",
        "test-path",
        "resolve-path",
        "get-item",
    ];

    if PURE_READONLY_CMDS.contains(&cmd.as_str()) {
        // `ping -t` on Windows runs indefinitely; treat endless ping as Caution.
        if cmd == "ping" && tokens[1..].iter().any(|t| t.eq_ignore_ascii_case("-t")) {
            return false;
        }
        return true;
    }

    let sub = tokens.get(1).map(|s| s.to_ascii_lowercase());
    match cmd.as_str() {
        "git" => match sub.as_deref() {
            Some("status" | "log" | "diff" | "show" | "rev-parse" | "describe") => true,
            Some("branch") => tokens[2..].iter().all(|arg| {
                matches!(
                    *arg,
                    "-a" | "-r" | "-v" | "-vv" | "--list" | "--show-current" | "--contains"
                )
            }),
            Some("remote") => tokens.get(2).copied() == Some("-v") && tokens.len() <= 3,
            _ => false,
        },
        "cargo" => matches!(
            sub.as_deref(),
            Some("--version" | "-v" | "version" | "check" | "clippy" | "metadata" | "tree")
        ),
        "rustc" | "rustup" | "node" | "python" | "python3" | "py" | "go" | "java" | "dotnet" => {
            tokens.len() == 2
                && matches!(
                    sub.as_deref(),
                    Some("--version" | "-v" | "version" | "--info")
                )
        }
        "npm" | "pnpm" | "yarn" => {
            matches!(sub.as_deref(), Some("-v" | "--version" | "list" | "ls"))
        }
        "pip" | "pip3" => matches!(sub.as_deref(), Some("--version" | "-v" | "list" | "show")),
        "wmux" => matches!(
            sub.as_deref(),
            Some("version" | "--version")
        ) || (sub.as_deref() == Some("daemon")
            && tokens.get(2).map(|s| s.to_ascii_lowercase()).as_deref() == Some("status")),
        _ => false,
    }
}

/// Redacts any occurrence of a secret key from logs or user-facing error messages.
pub fn redact_secret(message: &str, secret: Option<&str>) -> String {
    let Some(sec) = secret.map(str::trim).filter(|s| s.len() >= 4) else {
        return message.to_string();
    };
    message.replace(sec, "[REDACTED]")
}

/// Truncates tool or terminal output to `max_lines` and `max_bytes`, keeping both head and tail
/// lines so trailing compiler/runtime error messages are never lost.
pub fn truncate_tool_output(raw: &str, max_lines: usize, max_bytes: usize) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();

    let line_capped = if max_lines > 0 && lines.len() > max_lines {
        let head_count = (max_lines / 3).max(1);
        let tail_count = max_lines.saturating_sub(head_count).max(1);
        let omitted = lines.len().saturating_sub(head_count + tail_count);
        let mut combined = Vec::with_capacity(head_count + tail_count + 1);
        combined.extend_from_slice(&lines[..head_count]);
        combined.push("");
        let marker = format!("... [已省略中间 {omitted} 行输出，共 {} 行] ...", lines.len());
        let mut res = combined.join("\n");
        res.push_str(&marker);
        res.push('\n');
        res.push_str(&lines[lines.len() - tail_count..].join("\n"));
        res
    } else {
        normalized
    };

    if max_bytes == 0 || line_capped.len() <= max_bytes {
        return line_capped;
    }

    let head_budget = (max_bytes / 3).max(64);
    let tail_budget = max_bytes.saturating_sub(head_budget + 48).max(64);
    let head_end = floor_char_boundary(&line_capped, head_budget);
    let tail_start = ceil_char_boundary(&line_capped, line_capped.len().saturating_sub(tail_budget));
    if head_end >= tail_start {
        let safe_end = floor_char_boundary(&line_capped, max_bytes);
        return line_capped[..safe_end].to_string();
    }

    let omitted_bytes = tail_start - head_end;
    format!(
        "{}\n... [输出超长，已省略中间 {omitted_bytes} 字节] ...\n{}",
        &line_capped[..head_end],
        &line_capped[tail_start..]
    )
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Prunes conversation history to at most `max_user_turns` user turns while preserving complete
/// `User -> Assistant(tool_calls) -> Tool` groups so OpenAI tool-call pairing never breaks.
pub fn prune_conversation_messages(
    messages: &[ChatMessage],
    max_user_turns: usize,
) -> Vec<ChatMessage> {
    if max_user_turns == 0 || messages.is_empty() {
        return Vec::new();
    }

    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| (m.role == ChatRole::User).then_some(idx))
        .collect();

    if user_indices.len() <= max_user_turns {
        return messages.to_vec();
    }

    let start_idx = user_indices[user_indices.len() - max_user_turns];
    messages[start_idx..].to_vec()
}

/// Splits an assistant Markdown message into prose blocks and fenced code blocks for rich UI rendering.
pub fn split_markdown_segments(text: &str) -> Vec<MarkdownSegment> {
    let mut segments = Vec::new();
    let mut rest = text;

    while let Some(fence_idx) = rest.find("```") {
        let before = rest[..fence_idx].trim();
        if !before.is_empty() {
            segments.push(MarkdownSegment::Prose(before.to_string()));
        }
        let after_open = &rest[fence_idx + 3..];
        let Some(nl_idx) = after_open.find('\n') else {
            let tail = rest[fence_idx..].trim();
            if !tail.is_empty() {
                segments.push(MarkdownSegment::Prose(tail.to_string()));
            }
            return segments;
        };
        let lang = after_open[..nl_idx].trim().to_string();
        let body_and_rest = &after_open[nl_idx + 1..];
        if let Some(close_idx) = body_and_rest.find("```") {
            let code = body_and_rest[..close_idx].trim_end().to_string();
            if !code.is_empty() {
                segments.push(MarkdownSegment::CodeBlock {
                    language: lang,
                    code,
                });
            }
            rest = &body_and_rest[close_idx + 3..];
        } else {
            // Unclosed code fence (e.g. still streaming in real time).
            let code = body_and_rest.trim_end().to_string();
            segments.push(MarkdownSegment::CodeBlock {
                language: lang,
                code,
            });
            return segments;
        }
    }

    let trailing = rest.trim();
    if !trailing.is_empty() {
        segments.push(MarkdownSegment::Prose(trailing.to_string()));
    }
    segments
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

/// Scans recent visible terminal output for command errors (matching the `💡` indicator).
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

pub fn build_agent_system_prompt(
    shell_name: &str,
    workspace_cwd: Option<&str>,
    active_pane_desc: &str,
) -> String {
    let cwd = workspace_cwd.unwrap_or("(未知)");
    format!(
        "你是内置于 Windows 原生多分屏终端工作台 `wmux` 的智能体（Workspace Agent）。\n\
         当前操作系统：Windows\n\
         当前工作区根目录：{cwd}\n\
         当前焦点分屏：{active_pane_desc}（默认 Shell：{shell_name}）\n\n\
         工作准则：\n\
         1. 若用户仅咨询简单命令写法、参数含义或概念解答，无需多余调用工具，直接用精炼中文回答，并将可执行命令放在带语言标记的三反引号代码块中（适配当前 Shell 语法，如 PowerShell 优先使用原生语法，避免不兼容 Bash 的连接符）。\n\
         2. 若用户需要排查环境/报错、检查代码配置、运行测试或编排前后端多服务联调，请主动组合调用工具（list_directory、read_file、search_files、git_inspect、list_panes、capture_pane、split_pane、run_command、open_editor）逐步完成闭环。\n\
         3. 分屏与防冲突：若目标分屏正在运行其他服务或程序，严禁直接向该分屏发送命令，应先调用 `split_pane` 新建空闲分屏再执行；启动 `npm run dev`、`cargo run` 等常驻不退出的服务时，`run_command` 的 `wait_mode` 必须设为 `\"startup\"`。\n\
         4. 回答保持简明扼要、结论先行，定位到具体报错文件与行号时可调用 `open_editor` 方便用户查看。"
    )
}

pub fn serialize_openai_messages(
    system_prompt: &str,
    messages: &[ChatMessage],
    model_name: &str,
) -> Vec<Value> {
    let include_reasoning = model_name.to_ascii_lowercase().contains("reasoner");
    let mut out = Vec::with_capacity(messages.len() + 1);
    if !system_prompt.trim().is_empty() {
        out.push(json!({
            "role": "system",
            "content": system_prompt,
        }));
    }

    for msg in messages {
        match msg.role {
            ChatRole::System => {
                out.push(json!({
                    "role": "system",
                    "content": msg.content,
                }));
            }
            ChatRole::User => {
                out.push(json!({
                    "role": "user",
                    "content": msg.content,
                }));
            }
            ChatRole::Assistant => {
                if msg.tool_calls.is_empty() {
                    let mut obj = json!({
                        "role": "assistant",
                        "content": msg.content,
                    });
                    if include_reasoning && !msg.reasoning.is_empty() {
                        obj["reasoning_content"] = Value::String(msg.reasoning.clone());
                    }
                    out.push(obj);
                } else {
                    let tcs: Vec<Value> = msg
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": if tc.arguments.trim().is_empty() {
                                        "{}".to_string()
                                    } else {
                                        tc.arguments.clone()
                                    }
                                }
                            })
                        })
                        .collect();
                    let content_val = if msg.content.is_empty() {
                        Value::Null
                    } else {
                        Value::String(msg.content.clone())
                    };
                    let mut obj = json!({
                        "role": "assistant",
                        "content": content_val,
                        "tool_calls": tcs,
                    });
                    if include_reasoning && !msg.reasoning.is_empty() {
                        obj["reasoning_content"] = Value::String(msg.reasoning.clone());
                    }
                    out.push(obj);
                }
            }
            ChatRole::Tool => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": msg.tool_call_id.clone().unwrap_or_else(|| "call_0".to_string()),
                    "content": msg.content,
                }));
            }
        }
    }

    out
}

#[derive(Default)]
struct ToolCallAccum {
    id: String,
    name: String,
    arguments: String,
    notified_start: bool,
}

/// Incremental SSE (`text/event-stream`) + non-SSE JSON fallback parser for OpenAI Chat Completions.
#[derive(Default)]
pub struct SseStreamParser {
    raw_buf: Vec<u8>,
    non_sse_buf: Vec<u8>,
    saw_sse_frame: bool,
    done: bool,
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, ToolCallAccum>,
}

impl SseStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<AiStreamEvent> {
        let mut events = Vec::new();
        if self.done || bytes.is_empty() {
            return events;
        }
        self.raw_buf.extend_from_slice(bytes);
        self.non_sse_buf.extend_from_slice(bytes);

        while let Some(nl_pos) = self.raw_buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.raw_buf.drain(..=nl_pos).collect();
            while matches!(line_bytes.last(), Some(b'\n' | b'\r')) {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(':') {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("data:") {
                self.saw_sse_frame = true;
                let data = rest.trim();
                if data == "[DONE]" {
                    self.done = true;
                    break;
                }
                self.parse_sse_json_chunk(data, &mut events);
            }
        }
        events
    }

    fn parse_sse_json_chunk(&mut self, data: &str, events: &mut Vec<AiStreamEvent>) {
        let Ok(val) = serde_json::from_str::<Value>(data) else {
            return;
        };
        let Some(choice) = val.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()) else {
            return;
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(r) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(|v| v.as_str())
                && !r.is_empty()
            {
                self.reasoning.push_str(r);
                events.push(AiStreamEvent::ReasoningDelta(r.to_string()));
            }
            if let Some(c) = delta.get("content").and_then(|v| v.as_str())
                && !c.is_empty()
            {
                self.content.push_str(c);
                events.push(AiStreamEvent::ContentDelta(c.to_string()));
            }
            if let Some(tc_arr) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for (pos, tc) in tc_arr.iter().enumerate() {
                    let idx = tc
                        .get("index")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize)
                        .unwrap_or(pos);
                    let entry = self.tool_calls.entry(idx).or_default();
                    if let Some(id) = tc.get("id").and_then(|v| v.as_str())
                        && !id.is_empty()
                    {
                        entry.id = id.to_string();
                    }
                    if let Some(func) = tc.get("function") {
                        if let Some(name_part) = func.get("name").and_then(|v| v.as_str())
                            && !name_part.is_empty()
                        {
                            entry.name.push_str(name_part);
                            if !entry.notified_start {
                                entry.notified_start = true;
                                events.push(AiStreamEvent::ToolCallStarted {
                                    index: idx,
                                    name: entry.name.clone(),
                                });
                            }
                        }
                        if let Some(arg_part) = func.get("arguments").and_then(|v| v.as_str()) {
                            entry.arguments.push_str(arg_part);
                        }
                    }
                }
            }
        }
    }

    pub fn finish(mut self, extra_events: &mut Vec<AiStreamEvent>) -> AssistantTurnOutput {
        // Flush any trailing `data:` line without a terminating `\n`.
        if !self.done && !self.raw_buf.is_empty() {
            let line = String::from_utf8_lossy(&self.raw_buf).into_owned();
            if let Some(rest) = line.trim().strip_prefix("data:") {
                self.saw_sse_frame = true;
                let data = rest.trim();
                if data != "[DONE]" {
                    self.parse_sse_json_chunk(data, extra_events);
                }
            }
        }

        // Non-SSE fallback: if an endpoint ignored `stream: true` and returned a single JSON object.
        if !self.saw_sse_frame
            && let Ok(val) = serde_json::from_slice::<Value>(&self.non_sse_buf)
            && let Some(msg) = val
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|a| a.first())
                .and_then(|c| c.get("message"))
        {
            if let Some(r) = msg
                .get("reasoning_content")
                .or_else(|| msg.get("reasoning"))
                .and_then(|v| v.as_str())
                && !r.is_empty()
            {
                self.reasoning.push_str(r);
                extra_events.push(AiStreamEvent::ReasoningDelta(r.to_string()));
            }
            if let Some(c) = msg.get("content").and_then(|v| v.as_str())
                && !c.is_empty()
            {
                self.content.push_str(c);
                extra_events.push(AiStreamEvent::ContentDelta(c.to_string()));
            }
            if let Some(tc_arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                for (idx, tc) in tc_arr.iter().enumerate() {
                    let id = tc
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let arguments = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}")
                        .to_string();
                    if !name.is_empty() {
                        extra_events.push(AiStreamEvent::ToolCallStarted {
                            index: idx,
                            name: name.clone(),
                        });
                        self.tool_calls.insert(
                            idx,
                            ToolCallAccum {
                                id,
                                name,
                                arguments,
                                notified_start: true,
                            },
                        );
                    }
                }
            }
        }

        let tool_calls = self
            .tool_calls
            .into_iter()
            .filter_map(|(idx, tc)| {
                let name = tc.name.trim().to_string();
                if name.is_empty() {
                    return None;
                }
                let id = if tc.id.trim().is_empty() {
                    format!("call_{idx}")
                } else {
                    tc.id
                };
                let arguments = if tc.arguments.trim().is_empty() {
                    "{}".to_string()
                } else {
                    tc.arguments
                };
                Some(ToolCall {
                    id,
                    name,
                    arguments,
                })
            })
            .collect();

        AssistantTurnOutput {
            content: self.content,
            reasoning: self.reasoning,
            tool_calls,
            tools_downgraded: false,
        }
    }
}

fn is_tools_unsupported_http_error(status_code: u32, body: &str) -> bool {
    if !matches!(status_code, 400 | 404 | 422 | 501) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    (lower.contains("tool") || lower.contains("function"))
        && (lower.contains("not support")
            || lower.contains("unsupported")
            || lower.contains("does not support")
            || lower.contains("unknown")
            || lower.contains("unrecognized")
            || lower.contains("invalid"))
}

/// Streams a multi-turn OpenAI-compatible Chat Completions request (with optional `tools` and
/// automatic HTTP 400 fallback for local/legacy models that do not implement Function Calling).
pub fn stream_ai_chat<F>(
    config: &AiConfig,
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[Value],
    cancel: &AtomicBool,
    mut on_event: F,
) -> Result<AssistantTurnOutput>
where
    F: FnMut(AiStreamEvent),
{
    let api_key = config.resolve_api_key();
    if api_key.is_none() && !config.is_local_endpoint() {
        bail!("尚未配置 AI API Key，请点击「AI 设置」填写 API Key 或配置本地 Ollama 地址");
    }
    let endpoint = parse_chat_completions_endpoint(&config.base_url)?;
    let pruned = prune_conversation_messages(messages, MAX_CONVERSATION_TURNS);
    let wire_messages = serialize_openai_messages(system_prompt, &pruned, config.model.trim());

    match stream_once(
        &endpoint,
        api_key.as_deref(),
        config.model.trim(),
        &wire_messages,
        tools,
        cancel,
        &mut on_event,
    ) {
        Ok(output) => Ok(output),
        Err(StreamAttemptError::ToolsUnsupported) if !tools.is_empty() => {
            on_event(AiStreamEvent::Notice(
                "当前模型不支持原生 tools 工具调用，已自动降级为纯流式问答模式".to_string(),
            ));
            // Strip any prior tool-call messages when falling back to plain chat mode.
            let plain_msgs: Vec<ChatMessage> = pruned
                .into_iter()
                .filter(|m| m.role == ChatRole::User || (m.role == ChatRole::Assistant && m.tool_calls.is_empty()))
                .collect();
            let plain_wire = serialize_openai_messages(system_prompt, &plain_msgs, config.model.trim());
            let mut out = stream_once(
                &endpoint,
                api_key.as_deref(),
                config.model.trim(),
                &plain_wire,
                &[],
                cancel,
                &mut on_event,
            )
            .map_err(|e| e.into_anyhow(api_key.as_deref()))?;
            out.tools_downgraded = true;
            Ok(out)
        }
        Err(err) => Err(err.into_anyhow(api_key.as_deref())),
    }
}

enum StreamAttemptError {
    ToolsUnsupported,
    Cancelled,
    Other(anyhow::Error),
}

impl StreamAttemptError {
    fn into_anyhow(self, api_key: Option<&str>) -> anyhow::Error {
        match self {
            Self::ToolsUnsupported => anyhow::anyhow!("当前模型接口不支持 tools 工具调用"),
            Self::Cancelled => anyhow::anyhow!("已取消生成"),
            Self::Other(err) => anyhow::anyhow!("{}", redact_secret(&format!("{err:#}"), api_key)),
        }
    }
}

fn stream_once<F>(
    endpoint: &ParsedHttpEndpoint,
    api_key: Option<&str>,
    model: &str,
    wire_messages: &[Value],
    tools: &[Value],
    cancel: &AtomicBool,
    on_event: &mut F,
) -> std::result::Result<AssistantTurnOutput, StreamAttemptError>
where
    F: FnMut(AiStreamEvent),
{
    if cancel.load(Ordering::Relaxed) {
        return Err(StreamAttemptError::Cancelled);
    }

    let mut req_body = json!({
        "model": model,
        "temperature": 0.2,
        "stream": true,
        "messages": wire_messages,
    });
    if !tools.is_empty() {
        req_body["tools"] = Value::Array(tools.to_vec());
    }
    let body_bytes =
        serde_json::to_vec(&req_body).map_err(|e| StreamAttemptError::Other(e.into()))?;

    let mut parser = SseStreamParser::new();
    let status_and_err = send_http_post_streaming(
        endpoint,
        api_key,
        &body_bytes,
        cancel,
        |chunk| {
            for ev in parser.push_bytes(chunk) {
                on_event(ev);
            }
        },
    )?;

    if let Some((status_code, err_body)) = status_and_err {
        if !tools.is_empty() && is_tools_unsupported_http_error(status_code, &err_body) {
            return Err(StreamAttemptError::ToolsUnsupported);
        }
        let preview: String = err_body.chars().take(240).collect();
        return Err(StreamAttemptError::Other(anyhow::anyhow!(
            "AI 接口返回 HTTP {status_code}: {}",
            redact_secret(&preview, api_key)
        )));
    }

    let mut tail_events = Vec::new();
    let output = parser.finish(&mut tail_events);
    for ev in tail_events {
        on_event(ev);
    }

    if output.content.trim().is_empty()
        && output.reasoning.trim().is_empty()
        && output.tool_calls.is_empty()
    {
        return Err(StreamAttemptError::Other(anyhow::anyhow!("AI 返回内容为空")));
    }

    Ok(output)
}

pub fn build_ai_messages(ctx: &AiQueryContext) -> (String, String) {
    let system_prompt = concat!(
        "你是内置于 Windows 原生终端工作台 wmux 的 AI 终端意图助手。\n",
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

/// Executes a synchronous OpenAI-compatible Chat Completions call via Windows native `winhttp.dll`.
pub fn query_ai_blocking(config: &AiConfig, ctx: &AiQueryContext) -> Result<AiSuggestion> {
    let api_key = config.resolve_api_key();
    if api_key.is_none() && !config.is_local_endpoint() {
        bail!("尚未配置 AI API Key，请点击「AI 设置」填写 API Key 或配置本地 Ollama 地址");
    }
    let endpoint = parse_chat_completions_endpoint(&config.base_url)?;
    let (system_msg, user_msg) = build_ai_messages(ctx);

    let req_body = json!({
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
mod winhttp_ffi {
    pub type HInternet = *mut core::ffi::c_void;
    pub const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    pub const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    pub const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    pub const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    #[link(name = "winhttp")]
    unsafe extern "system" {
        pub fn WinHttpOpen(
            psz_agent_w: *const u16,
            dw_access_type: u32,
            psz_proxy_w: *const u16,
            psz_proxy_bypass_w: *const u16,
            dw_flags: u32,
        ) -> HInternet;
        pub fn WinHttpSetTimeouts(
            h_internet: HInternet,
            n_resolve_timeout: i32,
            n_connect_timeout: i32,
            n_send_timeout: i32,
            n_receive_timeout: i32,
        ) -> i32;
        pub fn WinHttpConnect(
            h_session: HInternet,
            pswz_server_name: *const u16,
            n_server_port: u16,
            dw_reserved: u32,
        ) -> HInternet;
        pub fn WinHttpOpenRequest(
            h_connect: HInternet,
            pwsz_verb: *const u16,
            pwsz_object_name: *const u16,
            pwsz_version: *const u16,
            pwsz_referrer: *const u16,
            ppwsz_accept_types: *const *const u16,
            dw_flags: u32,
        ) -> HInternet;
        pub fn WinHttpSendRequest(
            h_request: HInternet,
            lpsz_headers: *const u16,
            dw_headers_length: u32,
            lp_optional: *const core::ffi::c_void,
            dw_optional_length: u32,
            dw_total_length: u32,
            dw_context: usize,
        ) -> i32;
        pub fn WinHttpReceiveResponse(
            h_request: HInternet,
            lp_reserved: *mut core::ffi::c_void,
        ) -> i32;
        pub fn WinHttpQueryHeaders(
            h_request: HInternet,
            dw_info_level: u32,
            pwsz_name: *const u16,
            lp_buffer: *mut core::ffi::c_void,
            lpdw_buffer_length: *mut u32,
            lpdw_index: *mut u32,
        ) -> i32;
        pub fn WinHttpReadData(
            h_request: HInternet,
            lp_buffer: *mut core::ffi::c_void,
            dw_number_of_bytes_to_read: u32,
            lpdw_number_of_bytes_read: *mut u32,
        ) -> i32;
        pub fn WinHttpCloseHandle(h_internet: HInternet) -> i32;
    }

    pub struct HandleGuard(pub HInternet);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    pub fn wide_null(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        v
    }
}

#[cfg(windows)]
fn send_http_post_streaming<F>(
    endpoint: &ParsedHttpEndpoint,
    api_key: Option<&str>,
    body: &[u8],
    cancel: &AtomicBool,
    mut on_chunk: F,
) -> std::result::Result<Option<(u32, String)>, StreamAttemptError>
where
    F: FnMut(&[u8]),
{
    use winhttp_ffi::*;

    let agent = wide_null(concat!("wmux/", env!("CARGO_PKG_VERSION")));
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
        return Err(StreamAttemptError::Other(anyhow::anyhow!(
            "WinHttpOpen failed"
        )));
    }
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 8_000, 10_000, 15_000, 90_000);
    }

    let host_w = wide_null(&endpoint.host);
    let connect =
        HandleGuard(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), endpoint.port, 0) });
    if connect.0.is_null() {
        return Err(StreamAttemptError::Other(anyhow::anyhow!(
            "无法连接 AI 服务主机 {}:{}",
            endpoint.host,
            endpoint.port
        )));
    }

    let verb_w = wide_null("POST");
    let path_w = wide_null(&endpoint.path);
    let flags = if endpoint.https {
        WINHTTP_FLAG_SECURE
    } else {
        0
    };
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
        return Err(StreamAttemptError::Other(anyhow::anyhow!(
            "WinHttpOpenRequest failed"
        )));
    }

    let mut headers = String::from(
        "Content-Type: application/json\r\nAccept: text/event-stream, application/json\r\n",
    );
    if let Some(key) = api_key
        && !key.trim().is_empty()
    {
        headers.push_str(&format!("Authorization: Bearer {}\r\n", key.trim()));
    }
    let headers_w = wide_null(&headers);
    let headers_len = (headers_w.len() - 1) as u32;

    if cancel.load(Ordering::Relaxed) {
        return Err(StreamAttemptError::Cancelled);
    }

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
        return Err(StreamAttemptError::Other(anyhow::anyhow!(
            "请求 AI 接口失败（{}:{}{}），请检查网络或 base_url 配置",
            endpoint.host,
            endpoint.port,
            endpoint.path
        )));
    }

    if unsafe { WinHttpReceiveResponse(request.0, core::ptr::null_mut()) } == 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(StreamAttemptError::Cancelled);
        }
        return Err(StreamAttemptError::Other(anyhow::anyhow!(
            "等待 AI 接口响应超时或连接中断"
        )));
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

    let is_ok = (200..300).contains(&status_code);
    let mut err_buf = Vec::new();
    let mut total_bytes = 0usize;
    let mut chunk = [0u8; 4096];

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(StreamAttemptError::Cancelled);
        }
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
            if cancel.load(Ordering::Relaxed) {
                return Err(StreamAttemptError::Cancelled);
            }
            return Err(StreamAttemptError::Other(anyhow::anyhow!(
                "读取 AI 响应流失败"
            )));
        }
        if read_bytes == 0 {
            break;
        }
        total_bytes += read_bytes as usize;
        if total_bytes > MAX_AI_STREAM_BYTES {
            return Err(StreamAttemptError::Other(anyhow::anyhow!(
                "AI 响应流超过 4 MiB 安全上限"
            )));
        }
        if is_ok {
            on_chunk(&chunk[..read_bytes as usize]);
        } else if err_buf.len() < 16 * 1024 {
            err_buf.extend_from_slice(&chunk[..read_bytes as usize]);
        }
    }

    if !is_ok {
        return Ok(Some((
            status_code,
            String::from_utf8_lossy(&err_buf).into_owned(),
        )));
    }

    Ok(None)
}

#[cfg(not(windows))]
fn send_http_post_streaming<F>(
    _endpoint: &ParsedHttpEndpoint,
    _api_key: Option<&str>,
    _body: &[u8],
    _cancel: &AtomicBool,
    _on_chunk: F,
) -> std::result::Result<Option<(u32, String)>, StreamAttemptError>
where
    F: FnMut(&[u8]),
{
    Err(StreamAttemptError::Other(anyhow::anyhow!(
        "WinHTTP transport is only supported on Windows"
    )))
}

#[cfg(windows)]
fn send_http_post_json(
    endpoint: &ParsedHttpEndpoint,
    api_key: Option<&str>,
    body: &[u8],
) -> Result<Vec<u8>> {
    use winhttp_ffi::*;

    let agent = wide_null(concat!("wmux/", env!("CARGO_PKG_VERSION")));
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
    let connect =
        HandleGuard(unsafe { WinHttpConnect(session.0, host_w.as_ptr(), endpoint.port, 0) });
    if connect.0.is_null() {
        bail!("无法连接 AI 服务主机 {}:{}", endpoint.host, endpoint.port);
    }

    let verb_w = wide_null("POST");
    let path_w = wide_null(&endpoint.path);
    let flags = if endpoint.https {
        WINHTTP_FLAG_SECURE
    } else {
        0
    };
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
