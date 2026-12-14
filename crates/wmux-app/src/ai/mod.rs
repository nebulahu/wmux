//! Core AI data types, prompt assembly, compaction/redaction, heuristic policies,
//! and multi-protocol LLM streaming transport (`OpenAI` / `Anthropic` / `Gemini`).

mod compaction;
mod policy;
mod prompt;
mod provider;

pub use compaction::{
    CompactionReport, compact_conversation_messages, prune_conversation_messages, redact_secret,
    redact_sensitive_tokens, truncate_tool_output,
};
pub use policy::{
    assess_command_risk, classify_agent_input, classify_shell_command_risk, detect_terminal_error,
    extract_screen_text, split_markdown_segments,
};
pub use prompt::{
    build_agent_system_prompt, build_agent_system_prompt_for_mode,
    build_agent_system_prompt_with_limits,
};
pub use provider::{
    LlmChatOptions, ParsedHttpEndpoint, SseStreamParser, parse_anthropic_messages_endpoint,
    parse_chat_completions_endpoint, parse_gemini_stream_endpoint, serialize_openai_messages,
    stream_ai_chat, stream_ai_chat_with_options,
};

use crate::config::AiProtocol;
use serde::{Deserialize, Serialize};

/// Hard step cap for default read-only Diagnose/Q&A mode.
pub const MAX_DIAGNOSE_AGENT_STEPS: usize = 2;
/// Hard step cap for explicit Execute mode (permanently replaces legacy 10/20-step loops).
pub const MAX_EXECUTE_AGENT_STEPS: usize = 6;
pub const MAX_AUTO_AGENT_STEPS: usize = MAX_EXECUTE_AGENT_STEPS;
pub const MAX_FULL_AUTO_AGENT_STEPS: usize = MAX_EXECUTE_AGENT_STEPS;
pub const MAX_CONVERSATION_TURNS: usize = 20;
pub const COMPACTION_TRIGGER_BYTES: usize = 96 * 1024;
pub const COMPACTION_KEEP_RECENT_MESSAGES: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Safe,
    Caution,
    Destructive,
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
