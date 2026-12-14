//! Secret redaction, tool output truncation, and turn-safe conversation compaction.

use crate::ai::{ChatMessage, ChatRole, ToolCall};
use serde_json::Value;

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
    let mut latest_user_goal: Option<String> = None;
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
                        if summary_lines.len() < 24 {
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
                if !first_line.is_empty() && !first_line.starts_with("[继续当前任务]") {
                    let clipped: String = first_line.chars().take(140).collect();
                    latest_user_goal = Some(clipped.clone());
                    summary_lines.push(format!("- 用户任务: {clipped}"));
                }
            }
            ChatRole::Assistant => {
                if !msg.tool_calls.is_empty() {
                    let briefs: Vec<String> = msg
                        .tool_calls
                        .iter()
                        .map(format_tool_call_brief_for_summary)
                        .collect();
                    summary_lines.push(format!("- 已执行工具: {}", briefs.join("; ")));
                }
                let first_line = msg
                    .content
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim();
                if !first_line.is_empty() {
                    let clipped: String = first_line.chars().take(160).collect();
                    summary_lines.push(format!("- 阶段结论: {clipped}"));
                }
            }
            ChatRole::Tool => {
                let name = msg.tool_name.as_deref().unwrap_or("tool");
                // Structured evidence extraction: preserve error lines, exit codes, modified file paths,
                // and listening ports even when they appear below line 1 of a tool output.
                let mut picked_lines: Vec<String> = Vec::new();
                if let Some(first) = msg.content.lines().find(|l| !l.trim().is_empty()) {
                    let clipped: String = first.trim().chars().take(120).collect();
                    picked_lines.push(clipped);
                }
                for line in msg.content.lines().skip(1) {
                    if picked_lines.len() >= 4 {
                        break;
                    }
                    let t = line.trim();
                    if t.is_empty() {
                        continue;
                    }
                    let lower = t.to_ascii_lowercase();
                    let is_high_signal = lower.contains("error")
                        || lower.contains("failed")
                        || lower.contains("exit")
                        || lower.contains("panic")
                        || lower.contains("port")
                        || lower.contains("pid")
                        || t.contains("已写入")
                        || t.contains("错误")
                        || t.contains("失败")
                        || t.contains("锁文件");
                    if is_high_signal {
                        let clipped: String = t.chars().take(120).collect();
                        if !picked_lines.iter().any(|existing| existing == &clipped) {
                            picked_lines.push(clipped);
                        }
                    }
                }
                if !picked_lines.is_empty() {
                    summary_lines.push(format!("- 工具证据({name}): {}", picked_lines.join(" | ")));
                }
            }
        }
    }

    // Keep the most recent 48 bullets and cap total summary at ~8 KiB, always preserving the latest user goal.
    if summary_lines.len() > 48 {
        let drop_n = summary_lines.len() - 48;
        summary_lines.drain(..drop_n);
    }
    if let Some(goal) = latest_user_goal {
        let goal_line = format!("- 用户任务: {goal}");
        if !summary_lines.iter().any(|l| l == &goal_line) {
            summary_lines.insert(0, goal_line);
        }
    }
    let mut summary = String::from(
        "[历史任务上下文摘要]\n以下为本工作区早前对话的自动压缩要点（已列出的文件/目录与命令结果请勿重复探查）：\n",
    );
    for line in summary_lines {
        if summary.len() + line.len() + 2 > 8 * 1024 {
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

fn format_tool_call_brief_for_summary(tc: &ToolCall) -> String {
    let Ok(val) = serde_json::from_str::<Value>(&tc.arguments) else {
        return tc.name.clone();
    };
    let target = match tc.name.as_str() {
        "read_file" | "list_directory" | "edit_file" | "write_file" => {
            val.get("path").and_then(|v| v.as_str())
        }
        "search_files" => val.get("pattern").and_then(|v| v.as_str()),
        "run_command" => val.get("command").and_then(|v| v.as_str()),
        "capture_pane" | "list_blocks" | "stop_process" | "restart_block" => {
            val.get("pane_id").and_then(|v| v.as_str())
        }
        _ => None,
    };
    match target.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => {
            let clipped: String = t.chars().take(72).collect();
            let suffix = if t.chars().count() > 72 { "…" } else { "" };
            format!("{}({clipped}{suffix})", tc.name)
        }
        None => tc.name.clone(),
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
