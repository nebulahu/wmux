//! Multi-protocol streaming LLM HTTP client (`OpenAI` / `Anthropic` / `Gemini`) over `winhttp.dll`.

use crate::ai::{
    AiStreamEvent, AssistantTurnOutput, ChatMessage, ChatRole, MAX_CONVERSATION_TURNS, ToolCall,
    prune_conversation_messages, redact_secret,
};
use crate::config::{AiConfig, AiProtocol};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// Maximum response stream read from a streaming SSE AI endpoint (4 MiB).
const MAX_AI_STREAM_BYTES: usize = 4 * 1024 * 1024;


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
    options: LlmChatOptions,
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
        "max_tokens": options.max_tokens.unwrap_or(4096),
        "stream": true,
        "messages": wire_messages,
    });
    if let Some(temp) = options.temperature {
        body["temperature"] = json!(temp);
    }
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
    options: LlmChatOptions,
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

    let mut gen_cfg = json!({ "temperature": options.temperature.unwrap_or(0.2) });
    if let Some(max_tok) = options.max_tokens {
        gen_cfg["maxOutputTokens"] = json!(max_tok);
    }
    let mut body = json!({
        "contents": wire_contents,
        "generationConfig": gen_cfg,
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
/// Per-request generation parameters (budgets & sampling) kept outside business prompts.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LlmChatOptions {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

pub fn stream_ai_chat<F>(
    config: &AiConfig,
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[Value],
    cancel: &AtomicBool,
    on_event: F,
) -> Result<AssistantTurnOutput>
where
    F: FnMut(AiStreamEvent),
{
    stream_ai_chat_with_options(
        config,
        system_prompt,
        messages,
        tools,
        LlmChatOptions::default(),
        cancel,
        on_event,
    )
}

pub fn stream_ai_chat_with_options<F>(
    config: &AiConfig,
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[Value],
    options: LlmChatOptions,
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
                options,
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
                        options,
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
            let req_body = build_anthropic_request_body(
                system_prompt,
                &pruned,
                eff.model.trim(),
                tools,
                options,
            );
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
            let req_body = build_gemini_request_body(system_prompt, &pruned, tools, options);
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

#[allow(clippy::too_many_arguments)]
fn stream_openai_once<F>(
    endpoint: &ParsedHttpEndpoint,
    api_key: Option<&str>,
    model: &str,
    wire_messages: &[Value],
    tools: &[Value],
    options: LlmChatOptions,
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
        "temperature": options.temperature.unwrap_or(0.2),
        "stream": true,
        "messages": wire_messages,
    });
    if let Some(max_tok) = options.max_tokens {
        req_body["max_tokens"] = json!(max_tok);
    }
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
