//! Stateless one-shot assists (NL2Cmd, debounced ghost suggestions, failed-block quick-fix).

use crate::ai::{
    AssistantTurnOutput, ChatMessage, redact_sensitive_tokens, truncate_tool_output,
};
use crate::ai_runtime::actor::{AgentActor, InternalEvent};
use crate::ai_runtime::ports::{LlmError, LlmRequest, LlmStreamItem};
use crate::ai_runtime::tools::resolve_pane_effective_cwd;
use crate::ai_runtime::{Nl2CmdStatus, OneShotAssist, RuntimeEvent, extract_single_shell_command};
use crate::config::AiModelRole;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

impl AgentActor {
    pub(super) async fn handle_assist(&mut self, request: OneShotAssist) {
        match request {
            OneShotAssist::Nl2Cmd { pane_id, intent } => {
                if !self.config.ai.is_ready() {
                    let _ = self.event_tx.send(RuntimeEvent::Toast {
                        message: "尚未配置 AI 模型，请先设置 API Key".to_string(),
                    });
                    let _ = self.event_tx.send(RuntimeEvent::AiNotConfigured {
                        target: None,
                        pane_id: Some(pane_id),
                    });
                    return;
                }
                let Some(ws_id) = self.ports.terminal.workspace_of_pane(pane_id) else {
                    return;
                };
                let ws_state = self
                    .ports
                    .terminal
                    .workspace_snapshot(ws_id)
                    .unwrap_or_default();
                let shell_name = ws_state
                    .pane(pane_id)
                    .map(|p| p.shell.name.clone())
                    .unwrap_or_else(|| "PowerShell".to_string());
                let cwd = resolve_pane_effective_cwd(&ws_state, Some(pane_id))
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| ".".to_string());

                let _ = self.event_tx.send(RuntimeEvent::Nl2CmdUpdated {
                    pane_id,
                    status: Nl2CmdStatus::Busy {
                        note: format!("✦ 正在为 {shell_name} 生成命令..."),
                    },
                });

                let ai_cfg = self.config.ai.effective_config_for_role(AiModelRole::Fast);
                let system_prompt = format!(
                    "你是终端命令生成器。目标 Shell：{shell_name}，当前目录：{cwd}。\n\
                     只输出一条可直接执行的单行 Shell 命令，不要任何 Markdown 代码块围栏、不要多余解释、不要前后缀。"
                );
                let req = LlmRequest {
                    config: ai_cfg,
                    system_prompt,
                    messages: vec![ChatMessage::user(intent)],
                    tools: Vec::new(),
                    max_tokens: Some(160),
                    temperature: Some(0.1),
                };
                let ports = self.ports.clone();
                let event_tx = self.event_tx.clone();
                tokio::spawn(async move {
                    let cancel = Arc::new(AtomicBool::new(false));
                    let out = collect_llm_turn(ports.llm.stream_turn(req, cancel)).await;
                    let status = match out {
                        Ok(turn) => {
                            let cleaned = extract_single_shell_command(&turn.content);
                            if cleaned.is_empty() {
                                Nl2CmdStatus::Failed {
                                    note: "⚠ 未能生成有效命令，请换个描述重试".to_string(),
                                }
                            } else {
                                Nl2CmdStatus::Generated {
                                    command: cleaned,
                                    note: "✦ 已生成命令，核对后按 Enter 执行（Esc 清空）"
                                        .to_string(),
                                }
                            }
                        }
                        Err(err) => Nl2CmdStatus::Failed {
                            note: format!("⚠ 命令生成失败：{err}"),
                        },
                    };
                    let _ = event_tx.send(RuntimeEvent::Nl2CmdUpdated { pane_id, status });
                });
            }

            OneShotAssist::CancelGhost { pane_id } => {
                if let Some(prev) = self.ghost_cancel.remove(&pane_id) {
                    prev.store(true, Ordering::Relaxed);
                }
                let seq = self.ghost_seq.entry(pane_id).or_insert(0);
                *seq = seq.wrapping_add(1);
            }

            OneShotAssist::GhostSuggestion {
                pane_id,
                prefix,
                after_block_finish,
            } => {
                if let Some(prev) = self.ghost_cancel.remove(&pane_id) {
                    prev.store(true, Ordering::Relaxed);
                }
                if !self.config.ai.ghost_suggestions
                    || !self.config.ai.is_ready()
                    || self
                        .config
                        .ai
                        .fast_profile
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                {
                    return;
                }
                let Some(ws_id) = self.ports.terminal.workspace_of_pane(pane_id) else {
                    return;
                };
                let Ok(ws_state) = self.ports.terminal.workspace_snapshot(ws_id) else {
                    return;
                };

                let seq = {
                    let e = self.ghost_seq.entry(pane_id).or_insert(0);
                    *e = e.wrapping_add(1);
                    *e
                };
                let cancel_flag = Arc::new(AtomicBool::new(false));
                self.ghost_cancel.insert(pane_id, cancel_flag.clone());

                let shell_name = ws_state
                    .pane(pane_id)
                    .map(|p| p.shell.name.clone())
                    .unwrap_or_else(|| "PowerShell".to_string());
                let cwd = resolve_pane_effective_cwd(&ws_state, Some(pane_id))
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| ".".to_string());
                let recent_blocks: String = ws_state
                    .blocks_for(pane_id)
                    .iter()
                    .rev()
                    .take(2)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|b| {
                        let tail: String = b
                            .lines
                            .iter()
                            .rev()
                            .take(4)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .map(|l| l.plain_text())
                            .collect::<Vec<_>>()
                            .join("\n");
                        let redacted = redact_sensitive_tokens(&tail);
                        format!(
                            "$ {}\n{}",
                            b.summary.command,
                            truncate_tool_output(&redacted, 4, 384)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n---\n");

                let ai_cfg = self.config.ai.effective_config_for_role(AiModelRole::Fast);
                let debounce = if after_block_finish {
                    self.config.tuning.ghost_debounce_after_block
                } else {
                    self.config.tuning.ghost_debounce_typing
                };
                let ports = self.ports.clone();
                let tx = self.internal_tx.clone();

                tokio::spawn(async move {
                    if !debounce.is_zero() {
                        tokio::time::sleep(debounce).await;
                    }
                    if cancel_flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let sys = format!(
                        "你是终端下一条命令预测器。目标 Shell：{shell_name}，目录：{cwd}。\n\
                         只输出一条最可能执行的单行命令（无解释、无 Markdown）。若当前输入前缀非空，输出必须以该前缀开头。无法预测则输出空行。"
                    );
                    let user_msg = format!(
                        "最近命令记录：\n{recent_blocks}\n\n当前输入前缀：`{prefix}`"
                    );
                    let req = LlmRequest {
                        config: ai_cfg,
                        system_prompt: sys,
                        messages: vec![ChatMessage::user(user_msg)],
                        tools: Vec::new(),
                        max_tokens: Some(96),
                        temperature: Some(0.1),
                    };
                    let out = collect_llm_turn(ports.llm.stream_turn(req, cancel_flag)).await;
                    let suggestion = out
                        .ok()
                        .map(|o| extract_single_shell_command(&o.content))
                        .filter(|s| {
                            !s.is_empty()
                                && s.len() <= 160
                                && (prefix.is_empty()
                                    || (s.len() > prefix.len() && s.starts_with(&prefix)))
                        });
                    let _ = tx.send(InternalEvent::GhostComputed {
                        pane_id,
                        seq,
                        prefix,
                        suggestion,
                    });
                });
            }

            OneShotAssist::FailedBlockQuickFix { pane_id, block } => {
                if !self.config.ai.ghost_suggestions
                    || !self.config.ai.is_ready()
                    || self
                        .config
                        .ai
                        .fast_profile
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                {
                    return;
                }
                let block_id = block.summary.id;
                if self
                    .shared
                    .quick_fixes
                    .read()
                    .ok()
                    .is_some_and(|m| m.contains_key(&(pane_id, block_id)))
                {
                    return;
                }
                let shell_name = self
                    .ports
                    .terminal
                    .workspace_of_pane(pane_id)
                    .and_then(|ws| self.ports.terminal.workspace_snapshot(ws).ok())
                    .and_then(|s| s.pane(pane_id).map(|p| p.shell.name.clone()))
                    .unwrap_or_else(|| "PowerShell".to_string());

                let tail: String = block
                    .lines
                    .iter()
                    .rev()
                    .take(16)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|l| l.plain_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                let redacted = redact_sensitive_tokens(&tail);
                let cmd = block.summary.command.clone();
                let ai_cfg = self.config.ai.effective_config_for_role(AiModelRole::Fast);
                let ports = self.ports.clone();
                let tx = self.internal_tx.clone();

                tokio::spawn(async move {
                    let sys = format!(
                        "你是终端报错速修专家（Shell：{shell_name}）。只输出一条最直接的单行修复命令，无 Markdown、无解释；若无法靠单条命令修复则输出空行。"
                    );
                    let user = format!(
                        "失败命令：`{cmd}`\n错误输出：\n{}",
                        truncate_tool_output(&redacted, 16, 1536)
                    );
                    let req = LlmRequest {
                        config: ai_cfg,
                        system_prompt: sys,
                        messages: vec![ChatMessage::user(user)],
                        tools: Vec::new(),
                        max_tokens: Some(160),
                        temperature: Some(0.1),
                    };
                    let cancel = Arc::new(AtomicBool::new(false));
                    let command = collect_llm_turn(ports.llm.stream_turn(req, cancel))
                        .await
                        .ok()
                        .map(|o| extract_single_shell_command(&o.content))
                        .filter(|s| !s.is_empty() && s.len() <= 180 && *s != cmd);
                    let _ = tx.send(InternalEvent::QuickFixComputed {
                        pane_id,
                        block_id,
                        command,
                    });
                });
            }
        }
    }

}

async fn collect_llm_turn(
    mut rx: mpsc::UnboundedReceiver<Result<LlmStreamItem, LlmError>>,
) -> Result<AssistantTurnOutput, LlmError> {
    while let Some(item) = rx.recv().await {
        match item {
            Ok(LlmStreamItem::Delta(_)) => {}
            Ok(LlmStreamItem::Finished(out)) => return Ok(out),
            Err(err) => return Err(err),
        }
    }
    Err(LlmError::Failed("LLM stream closed unexpectedly".to_string()))
}
