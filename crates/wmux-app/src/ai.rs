use crate::config::{AiConfig, AiProtocol};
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
pub const COMPACTION_TRIGGER_BYTES: usize = 48 * 1024;
pub const COMPACTION_KEEP_RECENT_MESSAGES: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionReport {
    pub compacted_messages: usize,
    pub kept_messages: usize,
}

/// Redacts API keys, Bearer tokens, and common credential assignments before persisting
/// AI transcripts to disk.
pub fn redact_sensitive_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    fn is_token_char(b: u8) -> bool {
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
    }

    fn starts_with_ci(hay: &[u8], pos: usize, needle: &[u8]) -> bool {
        pos + needle.len() <= hay.len() && hay[pos..pos + needle.len()].eq_ignore_ascii_case(needle)
    }

    while i < len {
        // 1. "Bearer <token>" or "Basic <token>"
        let auth_prefix_len = if starts_with_ci(bytes, i, b"bearer ") {
            Some(7)
        } else if starts_with_ci(bytes, i, b"basic ") {
            Some(6)
        } else {
            None
        };
        if let Some(plen) = auth_prefix_len {
            let mut j = i + plen;
            while j < len && bytes[j] == b' ' {
                j += 1;
            }
            let tok_start = j;
            while j < len && is_token_char(bytes[j]) {
                j += 1;
            }
            if j - tok_start >= 8 {
                out.push_str(&text[i..tok_start]);
                out.push_str("[REDACTED]");
                i = j;
                continue;
            }
        }

        // 2. Well-known API key prefixes (OpenAI/Anthropic/DashScope/Gemini/GitHub/Slack/AWS)
        let prefixes: &[(&[u8], usize)] = &[
            (b"sk-", 12),
            (b"AIza", 20),
            (b"ghp_", 16),
            (b"gho_", 16),
            (b"github_pat_", 16),
            (b"xoxb-", 12),
            (b"xoxp-", 12),
            (b"AKIA", 16),
        ];
        let mut matched_prefix = false;
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_boundary {
            for &(prefix, min_tail) in prefixes {
                if i + prefix.len() <= len && &bytes[i..i + prefix.len()] == prefix {
                    let mut j = i + prefix.len();
                    while j < len && is_token_char(bytes[j]) {
                        j += 1;
                    }
                    if j - (i + prefix.len()) >= min_tail {
                        out.push_str(&text[i..i + prefix.len()]);
                        out.push_str("[REDACTED]");
                        i = j;
                        matched_prefix = true;
                        break;
                    }
                }
            }
            if matched_prefix {
                continue;
            }
        }

        // 3. Key-value & JSON/HTTP header secret assignments (`api_key=...`, `"api_key": "..."`, `x-api-key: ...`)
        if at_boundary {
            let kv_keys: &[&[u8]] = &[
                b"x-goog-api-key",
                b"x-api-key",
                b"anthropic_api_key",
                b"gemini_api_key",
                b"api-key",
                b"api_key",
                b"apikey",
                b"access_token",
                b"auth_token",
                b"private_key",
                b"secret_key",
                b"client_secret",
                b"token",
                b"secret",
                b"password",
            ];
            let mut matched_kv = false;
            for &k in kv_keys {
                if starts_with_ci(bytes, i, k) {
                    let mut sep = i + k.len();
                    while sep < len && matches!(bytes[sep], b' ' | b'\t' | b'"' | b'\'' | b'\\') {
                        sep += 1;
                    }
                    if sep < len && matches!(bytes[sep], b'=' | b':') {
                        let mut v_start = sep + 1;
                        while v_start < len
                            && matches!(bytes[v_start], b' ' | b'\t' | b'"' | b'\'' | b'\\')
                        {
                            v_start += 1;
                        }
                        let mut v_end = v_start;
                        while v_end < len && is_token_char(bytes[v_end]) {
                            v_end += 1;
                        }
                        if v_end - v_start >= 8
                            && !&text[v_start..v_end].eq_ignore_ascii_case("[REDACTED]")
                        {
                            out.push_str(&text[i..v_start]);
                            out.push_str("[REDACTED]");
                            i = v_end;
                            matched_kv = true;
                            break;
                        }
                    }
                }
            }
            if matched_kv {
                continue;
            }
        }

        // Advance one UTF-8 char
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Compacts long workspace AI histories into a structured `[历史任务上下文摘要]` system message
/// while preserving recent turns and never splitting `Assistant(tool_calls)` from their `Tool` replies.
pub fn compact_conversation_messages(
    messages: &mut Vec<ChatMessage>,
    max_messages: usize,
    max_bytes: usize,
    keep_recent: usize,
) -> Option<CompactionReport> {
    let total_bytes: usize = messages
        .iter()
        .map(|m| {
            m.content.len()
                + m.reasoning.len()
                + m.tool_calls
                    .iter()
                    .map(|tc| tc.name.len() + tc.arguments.len())
                    .sum::<usize>()
        })
        .sum();
    if messages.len() <= max_messages && total_bytes <= max_bytes {
        return None;
    }

    // Never count leading `System` summaries as compressible turns (prevents no-op compaction loops).
    let first_non_sys = messages
        .iter()
        .position(|m| m.role != ChatRole::System)
        .unwrap_or(messages.len());
    if messages.len().saturating_sub(first_non_sys) <= keep_recent.max(2) {
        return None;
    }

    let target_split = messages.len().saturating_sub(keep_recent.max(2));
    // Prefer splitting at a `ChatRole::User` boundary strictly past `first_non_sys` so at least one
    // real non-system turn is compacted.
    let mut split_idx = ((first_non_sys + 1)..=target_split)
        .rev()
        .find(|&idx| messages[idx].role == ChatRole::User);
    if split_idx.is_none() {
        split_idx = (target_split + 1..messages.len().saturating_sub(1))
            .find(|&idx| messages[idx].role == ChatRole::User);
    }

    // Fallback for a very long single user turn (many Assistant+Tool steps): split at a safe
    // boundary where `messages[idx]` is an `Assistant` (never a `Tool` message).
    let mut inject_user_anchor = false;
    if split_idx.is_none() {
        split_idx = ((first_non_sys + 1)..=target_split)
            .rev()
            .find(|&idx| messages[idx].role == ChatRole::Assistant);
        if split_idx.is_some() {
            inject_user_anchor = true;
        }
    }

    let split_idx = split_idx?;
    if split_idx <= first_non_sys {
        return None;
    }

    let mut summary_lines: Vec<String> = Vec::new();
    for msg in &messages[..split_idx] {
        match msg.role {
            ChatRole::System => {
                if msg.content.contains("[历史任务上下文摘要]") {
                    for line in msg.content.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty()
                            || trimmed.starts_with("[历史任务上下文摘要]")
                            || trimmed.starts_with("以下为本工作区早前对话的自动压缩要点")
                        {
                            continue;
                        }
                        if summary_lines.len() < 18 {
                            summary_lines.push(trimmed.to_string());
                        }
                    }
                }
            }
            ChatRole::User => {
                let first_line = msg
                    .content
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim();
                if !first_line.is_empty() {
                    let clipped: String = first_line.chars().take(120).collect();
                    summary_lines.push(format!("- 用户任务: {clipped}"));
                }
            }
            ChatRole::Assistant => {
                if !msg.tool_calls.is_empty() {
                    let names: Vec<&str> = msg.tool_calls.iter().map(|tc| tc.name.as_str()).collect();
                    summary_lines.push(format!("- 调用工具: {}", names.join(", ")));
                }
                let first_line = msg
                    .content
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim();
                if !first_line.is_empty() {
                    let clipped: String = first_line.chars().take(140).collect();
                    summary_lines.push(format!("- 阶段结论: {clipped}"));
                }
            }
            ChatRole::Tool => {
                let name = msg.tool_name.as_deref().unwrap_or("tool");
                let first_line = msg
                    .content
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim();
                if !first_line.is_empty() {
                    let clipped: String = first_line.chars().take(100).collect();
                    summary_lines.push(format!("- 工具结果({name}): {clipped}"));
                }
            }
        }
    }

    // Keep the most recent 32 bullets and cap total summary at ~6 KiB.
    if summary_lines.len() > 32 {
        let drop_n = summary_lines.len() - 32;
        summary_lines.drain(..drop_n);
    }
    let mut summary = String::from("[历史任务上下文摘要]\n以下为本工作区早前对话的自动压缩要点：\n");
    for line in summary_lines {
        if summary.len() + line.len() + 2 > 6 * 1024 {
            break;
        }
        summary.push_str(&line);
        summary.push('\n');
    }

    let compacted_non_sys = split_idx.saturating_sub(first_non_sys);
    let tail: Vec<ChatMessage> = messages.split_off(split_idx);
    let kept_messages = tail.len();
    messages.clear();
    messages.push(ChatMessage {
        role: ChatRole::System,
        content: summary,
        reasoning: String::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        tool_name: None,
    });
    if inject_user_anchor {
        messages.push(ChatMessage::user(
            "[继续当前任务] 以上摘要包含本轮早期步骤，请基于下方近期工具结果继续推进。",
        ));
    }
    messages.extend(tail);

    Some(CompactionReport {
        compacted_messages: compacted_non_sys,
        kept_messages,
    })
}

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

pub const AI_PROVIDER_PRESETS: &[(&str, AiProtocol, &str, &str)] = &[
    (
        "阿里云百炼 (Qwen)",
        AiProtocol::OpenAiCompatible,
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "qwen-plus",
    ),
    (
        "DeepSeek",
        AiProtocol::OpenAiCompatible,
        "https://api.deepseek.com/v1",
        "deepseek-chat",
    ),
    (
        "OpenAI",
        AiProtocol::OpenAiCompatible,
        "https://api.openai.com/v1",
        "gpt-4o-mini",
    ),
    (
        "Claude (Anthropic)",
        AiProtocol::AnthropicMessages,
        "https://api.anthropic.com",
        "claude-sonnet-4-20250514",
    ),
    (
        "Gemini (Google)",
        AiProtocol::Gemini,
        "https://generativelanguage.googleapis.com/v1beta",
        "gemini-2.5-flash",
    ),
    (
        "本地 Ollama",
        AiProtocol::OpenAiCompatible,
        "http://localhost:11434/v1",
        "qwen2.5-coder:7b",
    ),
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
    // Preserve leading `ChatRole::System` compaction summaries across turn pruning.
    let mut out: Vec<ChatMessage> = messages
        .iter()
        .take_while(|m| m.role == ChatRole::System)
        .cloned()
        .collect();
    out.extend_from_slice(&messages[start_idx..]);
    out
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

fn parse_base_url(base_url: &str) -> Result<(bool, String, u16, String)> {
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

    Ok((https, host, port, base_path.trim_end_matches('/').to_string()))
}

pub fn parse_chat_completions_endpoint(base_url: &str) -> Result<ParsedHttpEndpoint> {
    let (https, host, port, base_path) = parse_base_url(base_url)?;
    let normalized_path = if base_path.ends_with("/chat/completions") {
        base_path
    } else if base_path.is_empty() {
        "/v1/chat/completions".to_string()
    } else {
        format!("{base_path}/chat/completions")
    };
    Ok(ParsedHttpEndpoint {
        https,
        host,
        port,
        path: normalized_path,
    })
}

pub fn parse_anthropic_messages_endpoint(base_url: &str) -> Result<ParsedHttpEndpoint> {
    let (https, host, port, base_path) = parse_base_url(base_url)?;
    let normalized_path = if base_path.ends_with("/messages") {
        base_path
    } else if base_path.ends_with("/v1") {
        format!("{base_path}/messages")
    } else if base_path.is_empty() {
        "/v1/messages".to_string()
    } else {
        format!("{base_path}/v1/messages")
    };
    Ok(ParsedHttpEndpoint {
        https,
        host,
        port,
        path: normalized_path,
    })
}

pub fn parse_gemini_stream_endpoint(base_url: &str, model: &str) -> Result<ParsedHttpEndpoint> {
    let (https, host, port, base_path) = parse_base_url(base_url)?;
    let clean_model = model.trim().trim_start_matches("models/");
    if clean_model.is_empty()
        || clean_model
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '?' | '#' | '/' | '\\'))
    {
        bail!("Gemini model name is invalid: `{clean_model}`");
    }
    let prefix = if base_path.is_empty() {
        "/v1beta".to_string()
    } else {
        base_path
    };
    let path = format!("{prefix}/models/{clean_model}:streamGenerateContent?alt=sse");
    Ok(ParsedHttpEndpoint {
        https,
        host,
        port,
        path,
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
         2. 若用户需要排查环境/报错、检查或修改代码、运行测试或编排前后端多服务联调，请主动组合调用工具（list_directory、read_file、search_files、git_inspect、edit_file、write_file、list_panes、capture_pane、split_pane、run_command、open_editor）逐步完成闭环；修改已有源码优先使用 `edit_file` 提交精确最小补丁（经用户 Diff 确认落盘），避免用脆弱的 Shell 重定向改文件。\n\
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
        if !self.saw_sse_frame {
            self.non_sse_buf.extend_from_slice(bytes);
        }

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

fn sanitize_gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema" | "$id" | "$defs" | "additionalProperties" | "default" | "title"
                ) {
                    continue;
                }
                if k == "properties" {
                    if let Value::Object(props) = v {
                        let mut clean_props = serde_json::Map::new();
                        for (pk, pv) in props {
                            clean_props.insert(pk.clone(), sanitize_gemini_schema(pv));
                        }
                        out.insert(k.clone(), Value::Object(clean_props));
                    }
                } else {
                    out.insert(k.clone(), sanitize_gemini_schema(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}

fn ensure_json_object(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    }
}

fn build_anthropic_request_body(
    system_prompt: &str,
    messages: &[ChatMessage],
    model: &str,
    tools: &[Value],
) -> Value {
    let mut system_parts = Vec::new();
    if !system_prompt.trim().is_empty() {
        system_parts.push(system_prompt.trim().to_string());
    }
    let mut anth_msgs: Vec<(String, Vec<Value>)> = Vec::new();
    let push_block = |list: &mut Vec<(String, Vec<Value>)>, role: &str, block: Value| {
        if let Some((last_role, blocks)) = list.last_mut()
            && last_role == role
        {
            blocks.push(block);
        } else {
            list.push((role.to_string(), vec![block]));
        }
    };

    for msg in messages {
        match msg.role {
            ChatRole::System => {
                if !msg.content.trim().is_empty() {
                    system_parts.push(msg.content.trim().to_string());
                }
            }
            ChatRole::User => {
                let text = if msg.content.is_empty() {
                    "(empty)"
                } else {
                    msg.content.as_str()
                };
                push_block(&mut anth_msgs, "user", json!({ "type": "text", "text": text }));
            }
            ChatRole::Assistant => {
                if !msg.content.is_empty() {
                    push_block(
                        &mut anth_msgs,
                        "assistant",
                        json!({ "type": "text", "text": msg.content }),
                    );
                }
                for tc in &msg.tool_calls {
                    push_block(
                        &mut anth_msgs,
                        "assistant",
                        json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": ensure_json_object(&tc.arguments),
                        }),
                    );
                }
            }
            ChatRole::Tool => {
                let tool_use_id = msg
                    .tool_call_id
                    .clone()
                    .unwrap_or_else(|| "toolu_0".to_string());
                push_block(
                    &mut anth_msgs,
                    "user",
                    json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": msg.content,
                    }),
                );
            }
        }
    }

    if anth_msgs
        .first()
        .is_some_and(|(role, _)| role != "user")
    {
        anth_msgs.insert(
            0,
            (
                "user".to_string(),
                vec![json!({ "type": "text", "text": "[继续对话]" })],
            ),
        );
    }

    let wire_messages: Vec<Value> = anth_msgs
        .into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect();

    let mut body = json!({
        "model": model,
        "max_tokens": 4096,
        "stream": true,
        "messages": wire_messages,
    });
    if !system_parts.is_empty() {
        body["system"] = Value::String(system_parts.join("\n\n"));
    }
    if !tools.is_empty() {
        let anth_tools: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let func = t.get("function")?;
                Some(json!({
                    "name": func.get("name")?.as_str()?,
                    "description": func.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                    "input_schema": func.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                }))
            })
            .collect();
        if !anth_tools.is_empty() {
            body["tools"] = Value::Array(anth_tools);
        }
    }
    body
}

#[derive(Default)]
struct AnthropicSseParser {
    raw_buf: Vec<u8>,
    non_sse_buf: Vec<u8>,
    saw_sse_frame: bool,
    done: bool,
    stream_error: Option<String>,
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, ToolCallAccum>,
}

impl AnthropicSseParser {
    fn push_bytes(&mut self, bytes: &[u8]) -> Vec<AiStreamEvent> {
        let mut events = Vec::new();
        if self.done || bytes.is_empty() {
            return events;
        }
        self.raw_buf.extend_from_slice(bytes);
        if !self.saw_sse_frame {
            self.non_sse_buf.extend_from_slice(bytes);
        }

        while let Some(nl_pos) = self.raw_buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.raw_buf.drain(..=nl_pos).collect();
            while matches!(line_bytes.last(), Some(b'\n' | b'\r')) {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("data:") {
                self.saw_sse_frame = true;
                self.parse_event_json(rest.trim(), &mut events);
            }
        }
        events
    }

    fn parse_event_json(&mut self, data: &str, events: &mut Vec<AiStreamEvent>) {
        let Ok(val) = serde_json::from_str::<Value>(data) else {
            return;
        };
        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match ev_type {
            "error" => {
                let msg = val
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Anthropic SSE error");
                self.stream_error = Some(msg.to_string());
                self.done = true;
            }
            "content_block_start" => {
                let idx = val.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                if let Some(block) = val.get("content_block")
                    && block.get("type").and_then(|v| v.as_str()) == Some("tool_use")
                {
                    let entry = self.tool_calls.entry(idx).or_default();
                    if let Some(id) = block.get("id").and_then(|v| v.as_str()) {
                        entry.id = id.to_string();
                    }
                    if let Some(name) = block.get("name").and_then(|v| v.as_str()) {
                        entry.name = name.to_string();
                        if !entry.notified_start {
                            entry.notified_start = true;
                            events.push(AiStreamEvent::ToolCallStarted {
                                index: idx,
                                name: entry.name.clone(),
                            });
                        }
                    }
                }
            }
            "content_block_delta" => {
                let idx = val.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                if let Some(delta) = val.get("delta") {
                    match delta.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(|v| v.as_str())
                                && !t.is_empty()
                            {
                                self.content.push_str(t);
                                events.push(AiStreamEvent::ContentDelta(t.to_string()));
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(|v| v.as_str())
                                && !t.is_empty()
                            {
                                self.reasoning.push_str(t);
                                events.push(AiStreamEvent::ReasoningDelta(t.to_string()));
                            }
                        }
                        "input_json_delta" => {
                            if let Some(part) = delta.get("partial_json").and_then(|v| v.as_str()) {
                                self.tool_calls.entry(idx).or_default().arguments.push_str(part);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_stop" => {
                self.done = true;
            }
            _ => {}
        }
    }

    fn finish(mut self, extra_events: &mut Vec<AiStreamEvent>) -> Result<AssistantTurnOutput> {
        if !self.raw_buf.is_empty() {
            let tail = String::from_utf8_lossy(&self.raw_buf).into_owned();
            if let Some(rest) = tail.trim().strip_prefix("data:") {
                self.saw_sse_frame = true;
                self.parse_event_json(rest.trim(), extra_events);
            }
        }
        if !self.saw_sse_frame && !self.non_sse_buf.is_empty()
            && let Ok(val) = serde_json::from_slice::<Value>(&self.non_sse_buf)
        {
            if val.get("type").and_then(|v| v.as_str()) == Some("error")
                && let Some(msg) = val
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
            {
                bail!("Anthropic API 错误: {msg}");
            }
            if let Some(blocks) = val.get("content").and_then(|v| v.as_array()) {
                for (idx, block) in blocks.iter().enumerate() {
                    match block.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                                self.content.push_str(t);
                                extra_events.push(AiStreamEvent::ContentDelta(t.to_string()));
                            }
                        }
                        "thinking" => {
                            if let Some(t) = block.get("thinking").and_then(|v| v.as_str()) {
                                self.reasoning.push_str(t);
                                extra_events.push(AiStreamEvent::ReasoningDelta(t.to_string()));
                            }
                        }
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(ToString::to_string)
                                .unwrap_or_else(|| format!("toolu_{idx}"));
                            let name = block
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let arguments = block
                                .get("input")
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "{}".to_string());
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
                        _ => {}
                    }
                }
            }
        }
        if let Some(err_msg) = self.stream_error {
            bail!("Anthropic API 流式错误: {err_msg}");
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
                    format!("toolu_{idx}")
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
        Ok(AssistantTurnOutput {
            content: self.content,
            reasoning: self.reasoning,
            tool_calls,
            tools_downgraded: false,
        })
    }
}

fn build_gemini_request_body(
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[Value],
) -> Value {
    let mut system_parts = Vec::new();
    if !system_prompt.trim().is_empty() {
        system_parts.push(system_prompt.trim().to_string());
    }
    let mut contents: Vec<(String, Vec<Value>)> = Vec::new();
    let push_part = |list: &mut Vec<(String, Vec<Value>)>, role: &str, part: Value| {
        if let Some((last_role, parts)) = list.last_mut()
            && last_role == role
        {
            parts.push(part);
        } else {
            list.push((role.to_string(), vec![part]));
        }
    };

    for msg in messages {
        match msg.role {
            ChatRole::System => {
                if !msg.content.trim().is_empty() {
                    system_parts.push(msg.content.trim().to_string());
                }
            }
            ChatRole::User => {
                push_part(&mut contents, "user", json!({ "text": msg.content }));
            }
            ChatRole::Assistant => {
                if !msg.content.is_empty() {
                    push_part(&mut contents, "model", json!({ "text": msg.content }));
                }
                for tc in &msg.tool_calls {
                    push_part(
                        &mut contents,
                        "model",
                        json!({
                            "functionCall": {
                                "name": tc.name,
                                "args": ensure_json_object(&tc.arguments),
                            }
                        }),
                    );
                }
            }
            ChatRole::Tool => {
                let name = msg
                    .tool_name
                    .clone()
                    .unwrap_or_else(|| "tool".to_string());
                push_part(
                    &mut contents,
                    "user",
                    json!({
                        "functionResponse": {
                            "name": name,
                            "response": { "output": msg.content }
                        }
                    }),
                );
            }
        }
    }

    let wire_contents: Vec<Value> = contents
        .into_iter()
        .map(|(role, parts)| json!({ "role": role, "parts": parts }))
        .collect();

    let mut body = json!({
        "contents": wire_contents,
        "generationConfig": { "temperature": 0.2 },
    });
    if !system_parts.is_empty() {
        body["systemInstruction"] = json!({
            "parts": [{ "text": system_parts.join("\n\n") }]
        });
    }
    if !tools.is_empty() {
        let decls: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let func = t.get("function")?;
                let name = func.get("name")?.as_str()?;
                let desc = func
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mut decl = json!({
                    "name": name,
                    "description": desc,
                });
                // Gemini `v1beta` rejects `parameters: { type: "object", properties: {} }` with HTTP 400.
                // Omit `parameters` when the sanitized object schema has no properties.
                if let Some(raw_params) = func.get("parameters") {
                    let clean = sanitize_gemini_schema(raw_params);
                    let has_non_empty_props = clean
                        .get("properties")
                        .and_then(|p| p.as_object())
                        .is_some_and(|m| !m.is_empty());
                    if has_non_empty_props {
                        decl["parameters"] = clean;
                    }
                }
                Some(decl)
            })
            .collect();
        if !decls.is_empty() {
            body["tools"] = json!([{ "functionDeclarations": decls }]);
        }
    }
    body
}

#[derive(Default)]
struct GeminiSseParser {
    raw_buf: Vec<u8>,
    non_sse_buf: Vec<u8>,
    saw_sse_frame: bool,
    stream_error: Option<String>,
    content: String,
    reasoning: String,
    tool_calls: Vec<ToolCall>,
}

impl GeminiSseParser {
    fn push_bytes(&mut self, bytes: &[u8]) -> Vec<AiStreamEvent> {
        let mut events = Vec::new();
        if bytes.is_empty() {
            return events;
        }
        self.raw_buf.extend_from_slice(bytes);
        if !self.saw_sse_frame {
            self.non_sse_buf.extend_from_slice(bytes);
        }

        while let Some(nl_pos) = self.raw_buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.raw_buf.drain(..=nl_pos).collect();
            while matches!(line_bytes.last(), Some(b'\n' | b'\r')) {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("data:") {
                self.saw_sse_frame = true;
                self.parse_payload(rest.trim(), &mut events);
            }
        }
        events
    }

    fn parse_payload(&mut self, data: &str, events: &mut Vec<AiStreamEvent>) {
        let Ok(val) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if let Some(err) = val.get("error") {
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Gemini API error");
            self.stream_error = Some(msg.to_string());
            return;
        }
        let Some(parts) = val
            .get("candidates")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.as_array())
        else {
            return;
        };
        for part in parts {
            let is_thought = part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
            if let Some(txt) = part.get("text").and_then(|v| v.as_str())
                && !txt.is_empty()
            {
                if is_thought {
                    self.reasoning.push_str(txt);
                    events.push(AiStreamEvent::ReasoningDelta(txt.to_string()));
                } else {
                    self.content.push_str(txt);
                    events.push(AiStreamEvent::ContentDelta(txt.to_string()));
                }
            }
            if let Some(fc) = part.get("functionCall")
                && let Some(name) = fc.get("name").and_then(|v| v.as_str())
                && !name.is_empty()
            {
                let idx = self.tool_calls.len();
                let args = fc
                    .get("args")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "{}".to_string());
                events.push(AiStreamEvent::ToolCallStarted {
                    index: idx,
                    name: name.to_string(),
                });
                self.tool_calls.push(ToolCall {
                    id: format!("gemini_call_{idx}"),
                    name: name.to_string(),
                    arguments: args,
                });
            }
        }
    }

    fn finish(mut self, extra_events: &mut Vec<AiStreamEvent>) -> Result<AssistantTurnOutput> {
        if !self.raw_buf.is_empty() {
            let tail = String::from_utf8_lossy(&self.raw_buf).into_owned();
            if let Some(rest) = tail.trim().strip_prefix("data:") {
                self.saw_sse_frame = true;
                self.parse_payload(rest.trim(), extra_events);
            }
        }
        if !self.saw_sse_frame && !self.non_sse_buf.is_empty()
            && let Ok(val) = serde_json::from_slice::<Value>(&self.non_sse_buf)
        {
            if let Some(arr) = val.as_array() {
                for item in arr {
                    self.parse_payload(&item.to_string(), extra_events);
                }
            } else {
                self.parse_payload(&val.to_string(), extra_events);
            }
        }
        if let Some(err_msg) = self.stream_error {
            bail!("Gemini API 流式错误: {err_msg}");
        }
        Ok(AssistantTurnOutput {
            content: self.content,
            reasoning: self.reasoning,
            tool_calls: self.tool_calls,
            tools_downgraded: false,
        })
    }
}

/// Streams a multi-turn AI chat request over Windows native `winhttp.dll`, dispatching cleanly
/// across OpenAI-compatible, native Anthropic Messages API (Claude), and Google Gemini protocols.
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
    let eff = config.effective_config();
    let api_key = config.resolve_api_key();
    if api_key.is_none() && !eff.is_local_endpoint() {
        bail!("尚未配置 AI API Key，请点击「AI 设置」填写 API Key 或配置本地 Ollama 地址");
    }
    let pruned = prune_conversation_messages(messages, MAX_CONVERSATION_TURNS);

    match eff.protocol {
        AiProtocol::OpenAiCompatible => {
            let endpoint = parse_chat_completions_endpoint(&eff.base_url)?;
            let wire_messages = serialize_openai_messages(system_prompt, &pruned, eff.model.trim());
            match stream_openai_once(
                &endpoint,
                api_key.as_deref(),
                eff.model.trim(),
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
                    let plain_msgs: Vec<ChatMessage> = pruned
                        .into_iter()
                        .filter(|m| {
                            m.role == ChatRole::User
                                || m.role == ChatRole::System
                                || (m.role == ChatRole::Assistant && m.tool_calls.is_empty())
                        })
                        .collect();
                    let plain_wire =
                        serialize_openai_messages(system_prompt, &plain_msgs, eff.model.trim());
                    let mut out = stream_openai_once(
                        &endpoint,
                        api_key.as_deref(),
                        eff.model.trim(),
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
        AiProtocol::AnthropicMessages => {
            let endpoint = parse_anthropic_messages_endpoint(&eff.base_url)?;
            let req_body =
                build_anthropic_request_body(system_prompt, &pruned, eff.model.trim(), tools);
            let body_bytes = serde_json::to_vec(&req_body)?;
            let mut extra_headers = vec![("anthropic-version".to_string(), "2023-06-01".to_string())];
            if let Some(key) = api_key.as_deref().filter(|k| !k.trim().is_empty()) {
                extra_headers.push(("x-api-key".to_string(), key.trim().to_string()));
            }
            let mut parser = AnthropicSseParser::default();
            let status_and_err = send_http_post_streaming(
                &endpoint,
                &extra_headers,
                &body_bytes,
                cancel,
                |chunk| {
                    for ev in parser.push_bytes(chunk) {
                        on_event(ev);
                    }
                },
            )
            .map_err(|e| e.into_anyhow(api_key.as_deref()))?;
            if let Some((status_code, err_body)) = status_and_err {
                let preview: String = err_body.chars().take(240).collect();
                bail!(
                    "Anthropic API 返回 HTTP {status_code}: {}",
                    redact_secret(&preview, api_key.as_deref())
                );
            }
            let mut tail_events = Vec::new();
            let output = parser
                .finish(&mut tail_events)
                .map_err(|e| anyhow::anyhow!("{}", redact_secret(&format!("{e:#}"), api_key.as_deref())))?;
            for ev in tail_events {
                on_event(ev);
            }
            if output.content.trim().is_empty()
                && output.reasoning.trim().is_empty()
                && output.tool_calls.is_empty()
            {
                bail!("Anthropic API 返回内容为空");
            }
            Ok(output)
        }
        AiProtocol::Gemini => {
            let endpoint = parse_gemini_stream_endpoint(&eff.base_url, eff.model.trim())?;
            let req_body = build_gemini_request_body(system_prompt, &pruned, tools);
            let body_bytes = serde_json::to_vec(&req_body)?;
            let mut extra_headers = Vec::new();
            if let Some(key) = api_key.as_deref().filter(|k| !k.trim().is_empty()) {
                extra_headers.push(("x-goog-api-key".to_string(), key.trim().to_string()));
            }
            let mut parser = GeminiSseParser::default();
            let status_and_err = send_http_post_streaming(
                &endpoint,
                &extra_headers,
                &body_bytes,
                cancel,
                |chunk| {
                    for ev in parser.push_bytes(chunk) {
                        on_event(ev);
                    }
                },
            )
            .map_err(|e| e.into_anyhow(api_key.as_deref()))?;
            if let Some((status_code, err_body)) = status_and_err {
                let preview: String = err_body.chars().take(240).collect();
                bail!(
                    "Gemini API 返回 HTTP {status_code}: {}",
                    redact_secret(&preview, api_key.as_deref())
                );
            }
            let mut tail_events = Vec::new();
            let output = parser
                .finish(&mut tail_events)
                .map_err(|e| anyhow::anyhow!("{}", redact_secret(&format!("{e:#}"), api_key.as_deref())))?;
            for ev in tail_events {
                on_event(ev);
            }
            if output.content.trim().is_empty()
                && output.reasoning.trim().is_empty()
                && output.tool_calls.is_empty()
            {
                bail!("Gemini API 返回内容为空");
            }
            Ok(output)
        }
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

fn stream_openai_once<F>(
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

    let mut extra_headers = Vec::new();
    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
        extra_headers.push(("Authorization".to_string(), format!("Bearer {}", key.trim())));
    }

    let mut parser = SseStreamParser::new();
    let status_and_err = send_http_post_streaming(
        endpoint,
        &extra_headers,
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

/// Executes a synchronous single-turn AI query respecting `active_profile` and all configured
/// protocols (OpenAI-compatible, Anthropic Messages API, Google Gemini) over `winhttp.dll`.
pub fn query_ai_blocking(config: &AiConfig, ctx: &AiQueryContext) -> Result<AiSuggestion> {
    let eff = config.effective_config();
    if eff.protocol != AiProtocol::OpenAiCompatible {
        let (system_msg, user_msg) = build_ai_messages(ctx);
        let cancel = AtomicBool::new(false);
        let out = stream_ai_chat(
            &eff,
            &system_msg,
            &[ChatMessage::user(user_msg)],
            &[],
            &cancel,
            |_| {},
        )?;
        if out.content.trim().is_empty() {
            bail!("AI 返回内容为空");
        }
        return Ok(parse_ai_suggestion(&out.content));
    }

    let api_key = config.resolve_api_key();
    if api_key.is_none() && !eff.is_local_endpoint() {
        bail!("尚未配置 AI API Key，请点击「AI 设置」填写 API Key 或配置本地 Ollama 地址");
    }
    let endpoint = parse_chat_completions_endpoint(&eff.base_url)?;
    let (system_msg, user_msg) = build_ai_messages(ctx);

    let req_body = json!({
        "model": eff.model.trim(),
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
    extra_headers: &[(String, String)],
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
    for (k, v) in extra_headers {
        let ck = k.trim().replace(['\r', '\n'], "");
        let cv = v.trim().replace(['\r', '\n'], "");
        if !ck.is_empty() && !cv.is_empty() {
            headers.push_str(&format!("{ck}: {cv}\r\n"));
        }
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
    _extra_headers: &[(String, String)],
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
