//! Conversational turn orchestration: prompt hydration, slash/workflow routing,
//! LLM streaming steps, and live terminal evidence assembly.

use crate::ai::{
    AiStreamEvent, COMPACTION_KEEP_RECENT_MESSAGES, COMPACTION_TRIGGER_BYTES, ChatMessage,
    MAX_CONVERSATION_TURNS, build_agent_system_prompt_with_limits, compact_conversation_messages,
    extract_screen_text, redact_sensitive_tokens, truncate_tool_output,
};
use crate::ai_runtime::actor::{AgentActor, InternalEvent};
use crate::ai_runtime::ports::{LlmError, LlmRequest, LlmStreamItem, WorkspaceTerminalState};
use crate::ai_runtime::session::{
    ActiveAgentRun, ActiveRunPhase, AgentDisplayItem, AgentSessionTarget, ContextAttachment,
    PendingAgentAction, ToolExecutionQueue, ToolStepStatus, detect_shell_continuation_prompt,
    now_epoch_ms, repair_dangling_tool_calls,
};
use crate::ai_runtime::tools::{
    extract_reasoning_preview_line, format_context_attachments_blocking,
    resolve_pane_effective_cwd, summarize_tool_call,
};
use crate::ai_runtime::{InputOrigin, RunControl, RuntimeEvent, UserInput};
use crate::ai_tools::{
    builtin_tool_definitions, readonly_tool_definitions, search_mcp_tools_definition,
    search_symbols_tool_definition,
};
use crate::config::{AiAgentMode, AiModelRole};
use crate::mcp_client::{MCP_DYNAMIC_DISCOVERY_THRESHOLD, mcp_tool_to_openai_schema};
use crate::project_rules::{
    expand_workflow_command, load_project_rules, load_project_workflows,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use wmux_protocol::model::{BlockId, BlockState, PaneId};

impl AgentActor {
    pub(super) async fn handle_submit(&mut self, target: AgentSessionTarget, input: UserInput) {
        let trimmed = input.text.trim().to_string();
        if trimmed.is_empty() && input.attachments.is_empty() {
            return;
        }
        let ws_id = target.ws_id();
        let is_inline = matches!(
            input.origin,
            InputOrigin::Inline { .. } | InputOrigin::Universal { .. }
        ) || target.is_pane();

        // 1. Handle slash commands uniformly across Universal / Inline / Sidebar.
        if trimmed.starts_with('/')
            && self
                .try_handle_slash_command(target, &trimmed, &input, is_inline)
                .await
        {
            return;
        }

        // Strip `@ai ` / `?` / `？` prefix when routed from universal input.
        let prompt_text = if matches!(input.origin, InputOrigin::Universal { .. }) {
            trimmed
                .strip_prefix("@ai ")
                .or_else(|| trimmed.strip_prefix('?'))
                .or_else(|| trimmed.strip_prefix('？'))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&trimmed)
                .to_string()
        } else {
            trimmed
        };

        // 2. Guard: AI configuration readiness check.
        if !self.config.ai.is_ready() {
            let ws_state = self.ports.terminal.workspace_snapshot(ws_id).ok();
            let after_blk = target
                .pane_id()
                .and_then(|pid| ws_state.as_ref().and_then(|s| s.latest_block_id(pid)));
            let sess = self.sessions.entry(target).or_default();
            if is_inline {
                sess.begin_inline_turn(
                    after_blk,
                    now_epoch_ms(),
                    input.attachments,
                    Some("未配置".to_string()),
                );
                sess.display_items.push(AgentDisplayItem::UserBubble {
                    prompt: prompt_text,
                    attached_screen: false,
                });
            }
            sess.display_items.push(AgentDisplayItem::SystemNotice {
                text: "尚未配置 AI API Key，请先在弹窗中配置百炼 Qwen / DeepSeek / OpenAI 或本地 Ollama。"
                    .to_string(),
                is_error: true,
            });
            self.publish_snapshot(target, true, true);
            let _ = self.event_tx.send(RuntimeEvent::AiNotConfigured {
                target: Some(target),
                pane_id: target.pane_id().or(input.preferred_pane),
            });
            return;
        }

        self.ensure_session_loaded(target);

        let Ok(ws_state) = self.ports.terminal.workspace_snapshot(ws_id) else {
            return;
        };

        let active_pane_id = input
            .preferred_pane
            .or_else(|| target.pane_id())
            .or_else(|| self.resolve_target_pane(target, &ws_state));
        let Some(active_pane_id) = active_pane_id else {
            return;
        };

        let after_blk = if is_inline {
            ws_state.latest_block_id(active_pane_id)
        } else {
            None
        };
        let agent_mode = self.effective_agent_mode(target);
        let is_diagnose_mode = agent_mode == AiAgentMode::Diagnose;
        let mode_label = Some(agent_mode.label().to_string());

        let run_id = self.next_run_id();
        let max_steps = self.max_auto_steps_for_mode(agent_mode);
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let include_live_screen = {
            let sess = self.sessions.entry(target).or_default();
            let _ = sess.cancel_active_run();
            sess.pending_action = None;
            sess.preferred_pane = input.preferred_pane.or(target.pane_id());
            sess.loop_guard.reset();
            repair_dangling_tool_calls(&mut sess.messages, "用户发起了新问题，跳过未执行操作");
            let take_attach = sess.attach_screen;
            sess.attach_screen = false;
            // Mark active synchronously so `wait_idle` is 100% race-free even while hydrating attachments.
            sess.active_run = Some(ActiveAgentRun {
                run_id,
                cancel_flag,
                phase: ActiveRunPhase::StreamingLlm {
                    step: 1,
                    max_steps,
                    status_preview: Some("准备上下文...".to_string()),
                },
            });
            take_attach || is_diagnose_mode
        };

        let has_slow_attachments = input.attachments.iter().any(|a| {
            matches!(
                a,
                ContextAttachment::File { .. } | ContextAttachment::GitDiff { .. }
            )
        });

        let evidence_pack = build_live_terminal_evidence_pack(
            &ws_state,
            active_pane_id,
            input.forced_screen_snippet.as_deref(),
            include_live_screen,
        );

        if !has_slow_attachments {
            let attachments_pack =
                format_context_attachments_blocking(&ws_state, active_pane_id, &input.attachments);
            let mut wire_parts = vec![prompt_text.clone()];
            if let Some(att_str) = attachments_pack {
                wire_parts.push(att_str);
            }
            if let Some(pack) = evidence_pack {
                wire_parts.push(pack);
            }
            let attached_screen = wire_parts.len() > 1;
            let wire_prompt = wire_parts.join("\n\n");
            self.finish_prompt_hydration(
                target,
                run_id,
                prompt_text,
                wire_prompt,
                attached_screen,
                input.attachments,
                after_blk,
                mode_label,
                is_inline,
            );
        } else {
            // Hydrate File / GitDiff attachments off the actor and GPUI threads!
            self.publish_snapshot(target, true, false);
            let tx = self.internal_tx.clone();
            let attachments_for_bg = input.attachments.clone();
            tokio::spawn(async move {
                let att_pack = tokio::task::spawn_blocking(move || {
                    format_context_attachments_blocking(
                        &ws_state,
                        active_pane_id,
                        &attachments_for_bg,
                    )
                })
                .await
                .ok()
                .flatten();

                let mut wire_parts = vec![prompt_text.clone()];
                if let Some(att_str) = att_pack {
                    wire_parts.push(att_str);
                }
                if let Some(pack) = evidence_pack {
                    wire_parts.push(pack);
                }
                let attached_screen = wire_parts.len() > 1;
                let wire_prompt = wire_parts.join("\n\n");
                let _ = tx.send(InternalEvent::PromptHydrated {
                    target,
                    run_id,
                    trimmed_prompt: prompt_text,
                    wire_prompt,
                    attached_screen,
                    attachments: input.attachments,
                    after_block: after_blk,
                    mode_label,
                    is_inline,
                });
            });
        }
    }

    /// Returns `true` if `trimmed` was fully handled as a slash command or workflow.
    async fn try_handle_slash_command(
        &mut self,
        target: AgentSessionTarget,
        trimmed: &str,
        input: &UserInput,
        is_inline: bool,
    ) -> bool {
        if trimmed.eq_ignore_ascii_case("/clear") {
            self.handle_control_run(target, RunControl::ClearSession).await;
            let _ = self.event_tx.send(RuntimeEvent::Toast {
                message: "✓ 已清空当前分屏 AI 会话".to_string(),
            });
            return true;
        }

        if trimmed.eq_ignore_ascii_case("/compact") {
            self.ensure_session_loaded(target);
            let compacted = self.sessions.get_mut(&target).and_then(|sess| {
                compact_conversation_messages(&mut sess.messages, 1, 1, 4).map(|rep| {
                    sess.display_items.push(AgentDisplayItem::SystemNotice {
                        text: format!(
                            "🗜 已手动压缩 {} 条历史消息，保留最近 {} 条。",
                            rep.compacted_messages, rep.kept_messages
                        ),
                        is_error: false,
                    });
                    rep.compacted_messages
                })
            });
            if let Some(n) = compacted {
                self.persist_session(target);
                self.publish_snapshot(target, true, true);
                let _ = self.event_tx.send(RuntimeEvent::Toast {
                    message: format!("🗜 已压缩 {n} 条对话"),
                });
            } else {
                let _ = self.event_tx.send(RuntimeEvent::Toast {
                    message: "当前对话较短，无需压缩".to_string(),
                });
            }
            return true;
        }

        for (prefix, mode) in [
            ("/plan", AiAgentMode::Plan),
            ("/diagnose", AiAgentMode::Diagnose),
            ("/execute", AiAgentMode::Execute),
        ] {
            if let Some(rest) = trimmed
                .strip_prefix(prefix)
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
            {
                self.set_session_agent_mode(target, mode, true);
                let body = rest.trim();
                if !body.is_empty() {
                    let mut next_input = input.clone();
                    next_input.text = body.to_string();
                    Box::pin(self.handle_submit(target, next_input)).await;
                }
                return true;
            }
        }

        if trimmed.eq_ignore_ascii_case("/rules") {
            let ws_state = self.ports.terminal.workspace_snapshot(target.ws_id()).ok();
            let pane_id = target
                .pane_id()
                .or(input.preferred_pane)
                .or_else(|| ws_state.as_ref().and_then(|s| self.resolve_target_pane(target, s)));
            let cwd = ws_state
                .as_ref()
                .and_then(|s| resolve_pane_effective_cwd(s, pane_id));
            let msg = match cwd {
                Some(dir) => {
                    let dir_display = dir.display().to_string();
                    let loaded = tokio::task::spawn_blocking(move || load_project_rules(&dir))
                        .await
                        .unwrap_or_default();
                    if loaded.sources.is_empty() {
                        format!(
                            "当前项目（{dir_display}）未检测到 `AGENTS.md`、`CLAUDE.md` 或 `.wmux/rules/*.md` 规则文件。"
                        )
                    } else {
                        let list: Vec<String> = loaded
                            .sources
                            .iter()
                            .map(|p| format!("• {}", p.display()))
                            .collect();
                        format!(
                            "已自动加载 {} 个项目 AI Rules（共 {} 字节）：\n{}",
                            loaded.sources.len(),
                            loaded.combined_prompt.len(),
                            list.join("\n")
                        )
                    }
                }
                None => "未能识别当前目录，无法检查项目 Rules。".to_string(),
            };
            let after_blk = pane_id
                .and_then(|pid| ws_state.as_ref().and_then(|s| s.latest_block_id(pid)));
            let sess = self.sessions.entry(target).or_default();
            if is_inline {
                sess.begin_inline_turn(
                    after_blk,
                    now_epoch_ms(),
                    Vec::new(),
                    Some("Rules".to_string()),
                );
            }
            sess.display_items.push(AgentDisplayItem::SystemNotice {
                text: msg,
                is_error: false,
            });
            self.publish_snapshot(target, true, true);
            return true;
        }

        if let Some(after_slash) = trimmed.strip_prefix('/')
            && let Some(pane_id) = target.pane_id().or(input.preferred_pane)
        {
            let (wf_name, wf_args) = match after_slash.split_once(char::is_whitespace) {
                Some((n, a)) => (n.trim().to_string(), a.trim().to_string()),
                None => (after_slash.trim().to_string(), String::new()),
            };
            if let Ok(ws_state) = self.ports.terminal.workspace_snapshot(target.ws_id())
                && let Some(dir) = resolve_pane_effective_cwd(&ws_state, Some(pane_id))
            {
                let wf_match = tokio::task::spawn_blocking(move || {
                    load_project_workflows(&dir)
                        .into_iter()
                        .find(|w| w.name.eq_ignore_ascii_case(&wf_name))
                })
                .await
                .ok()
                .flatten();
                if let Some(wf) = wf_match {
                    let expanded = expand_workflow_command(&wf.command, &wf_args);
                    let _ = self.event_tx.send(RuntimeEvent::WorkflowExpanded {
                        pane_id,
                        workflow_name: wf.name,
                        command: expanded,
                    });
                    return true;
                }
            }
        }

        false
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_prompt_hydration(
        &mut self,
        target: AgentSessionTarget,
        run_id: u64,
        trimmed_prompt: String,
        wire_prompt: String,
        attached_screen: bool,
        attachments: Vec<ContextAttachment>,
        after_block: Option<BlockId>,
        mode_label: Option<String>,
        is_inline: bool,
    ) {
        let is_current = self
            .sessions
            .get(&target)
            .and_then(|s| s.active_run.as_ref())
            .is_some_and(|r| r.run_id == run_id);
        if !is_current {
            return;
        }
        if let Some(sess) = self.sessions.get_mut(&target) {
            if is_inline {
                sess.begin_inline_turn(after_block, now_epoch_ms(), attachments, mode_label);
            }
            sess.display_items.push(AgentDisplayItem::UserBubble {
                prompt: trimmed_prompt,
                attached_screen,
            });
            sess.messages.push(ChatMessage::user(wire_prompt));
        }
        self.start_agent_llm_step(target, 0, false, Some(run_id));
    }

    pub(super) fn start_agent_llm_step(
        &mut self,
        target: AgentSessionTarget,
        auto_steps_used: usize,
        tools_downgraded: bool,
        reuse_run_id: Option<u64>,
    ) {
        let ws_id = target.ws_id();
        let ws_state = self
            .ports
            .terminal
            .workspace_snapshot(ws_id)
            .unwrap_or_else(|_| WorkspaceTerminalState {
                ws_id,
                ..Default::default()
            });
        let active_pane_id = self.resolve_target_pane(target, &ws_state);
        let active_pane = active_pane_id.and_then(|pid| ws_state.pane(pid));
        let effective_cwd = resolve_pane_effective_cwd(&ws_state, active_pane_id)
            .map(|p| p.to_string_lossy().into_owned());
        let shell_name = active_pane
            .map(|p| p.shell.name.clone())
            .unwrap_or_else(|| "PowerShell".to_string());
        let active_pane_base = active_pane
            .map(|p| {
                format!(
                    "pane_id={} (短ID: {}, 标题: {}, 目录: {})",
                    p.id,
                    p.id.short(),
                    p.title,
                    effective_cwd.as_deref().unwrap_or("~")
                )
            })
            .unwrap_or_else(|| "(无活动分屏)".to_string());

        let running_proc_notes: Vec<String> = ws_state
            .panes
            .iter()
            .filter_map(|p| {
                let active = ws_state.active_block_for(p.id)?;
                if let Some(proc_info) = &active.process {
                    let ports: Vec<String> = proc_info
                        .listening_ports
                        .iter()
                        .map(|pt| format!(":{pt}"))
                        .collect();
                    Some(format!(
                        "#{} `{}`({} PID:{}{})",
                        p.id.short(),
                        active.command,
                        proc_info.name,
                        proc_info.pid,
                        if ports.is_empty() {
                            String::new()
                        } else {
                            format!(" 端口 {}", ports.join(","))
                        }
                    ))
                } else {
                    Some(format!("#{} `{}`", p.id.short(), active.command))
                }
            })
            .collect();
        let active_pane_desc = if running_proc_notes.is_empty() {
            active_pane_base
        } else {
            format!(
                "{active_pane_base}；当前工作区活跃进程：[{}]",
                running_proc_notes.join("; ")
            )
        };

        let agent_mode = self.effective_agent_mode(target);
        let max_steps = self.max_auto_steps_for_mode(agent_mode);
        let base_system_prompt = build_agent_system_prompt_with_limits(
            agent_mode,
            &shell_name,
            effective_cwd.as_deref(),
            &active_pane_desc,
            max_steps,
        );

        let ai_cfg = match agent_mode {
            AiAgentMode::Plan => self.config.ai.effective_config_for_role(AiModelRole::Plan),
            AiAgentMode::Execute => self.config.ai.effective_config_for_role(AiModelRole::Execute),
            AiAgentMode::Diagnose => self.config.ai.effective_config(),
        };

        let cached_mcp_tools = self.mcp_tools_cache.clone();
        let allow_execute_tools = !tools_downgraded && agent_mode == AiAgentMode::Execute;
        let need_mcp_discovery = allow_execute_tools
            && !self.mcp_tools_loaded
            && ai_cfg.mcp_servers.iter().any(|s| s.enabled);
        let active_mcp_names: HashSet<String> = self
            .sessions
            .get(&target)
            .map(|s| s.active_mcp_tools.clone())
            .unwrap_or_default();

        let mut tools = if tools_downgraded {
            Vec::new()
        } else if agent_mode == AiAgentMode::Diagnose {
            readonly_tool_definitions()
        } else if agent_mode == AiAgentMode::Plan {
            let mut t = readonly_tool_definitions();
            t.push(search_symbols_tool_definition());
            t
        } else {
            let mut t = builtin_tool_definitions();
            t.push(search_symbols_tool_definition());
            if cached_mcp_tools.len() > MCP_DYNAMIC_DISCOVERY_THRESHOLD {
                t.push(search_mcp_tools_definition());
                for spec in &cached_mcp_tools {
                    if active_mcp_names.contains(&spec.namespaced_name) {
                        t.push(mcp_tool_to_openai_schema(spec));
                    }
                }
            } else {
                for spec in &cached_mcp_tools {
                    t.push(mcp_tool_to_openai_schema(spec));
                }
            }
            t
        };

        let run_id = reuse_run_id.unwrap_or_else(|| self.next_run_id());
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_for_task = cancel_flag.clone();
        let now_ms = now_epoch_ms();

        let (messages_snapshot, bubble_id) = {
            let sess = self.sessions.entry(target).or_default();
            if sess.current_trace.is_none() {
                sess.begin_trace(run_id, now_ms);
            }
            if let Some(report) = compact_conversation_messages(
                &mut sess.messages,
                MAX_CONVERSATION_TURNS,
                COMPACTION_TRIGGER_BYTES,
                COMPACTION_KEEP_RECENT_MESSAGES,
            ) {
                if let Some(tr) = sess.current_trace.as_mut() {
                    tr.compacted_messages += report.compacted_messages;
                }
                sess.display_items.push(AgentDisplayItem::SystemNotice {
                    text: format!(
                        "🗜 已自动压缩较早 {} 条上下文为结构化证据摘要，保留最近 {} 条对话。",
                        report.compacted_messages, report.kept_messages
                    ),
                    is_error: false,
                });
            }
            let msg_bytes: usize = sess
                .messages
                .iter()
                .map(|m| m.content.len() + m.tool_calls.iter().map(|tc| tc.arguments.len()).sum::<usize>())
                .sum();
            if let Some(tr) = sess.current_trace.as_mut() {
                tr.llm_steps += 1;
                tr.prompt_bytes_total += base_system_prompt.len() + msg_bytes;
                tr.model_used = ai_cfg.effective_config().model;
                tr.agent_mode = agent_mode;
            }
            let bid = sess.alloc_item_id();
            sess.display_items.push(AgentDisplayItem::AssistantBubble {
                id: bid,
                reasoning: String::new(),
                reasoning_expanded: false,
                content: String::new(),
                streaming: true,
            });
            sess.active_run = Some(ActiveAgentRun {
                run_id,
                cancel_flag,
                phase: ActiveRunPhase::StreamingLlm {
                    step: auto_steps_used + 1,
                    max_steps,
                    status_preview: None,
                },
            });
            (sess.messages.clone(), bid)
        };
        self.publish_snapshot(target, true, false);

        let ports = self.ports.clone();
        let tx = self.internal_tx.clone();
        let rules_dir = effective_cwd.map(PathBuf::from);

        tokio::spawn(async move {
            // Load project rules off the actor/UI threads.
            let mut system_prompt = base_system_prompt;
            if let Some(dir) = rules_dir {
                let rules = tokio::task::spawn_blocking(move || load_project_rules(&dir))
                    .await
                    .unwrap_or_default();
                if !rules.combined_prompt.is_empty() {
                    system_prompt.push_str("\n\n【自动加载的项目级规范（Rules）】\n");
                    system_prompt.push_str(&rules.combined_prompt);
                }
            }

            if need_mcp_discovery && !cancel_for_task.load(Ordering::Relaxed) {
                let report = ports
                    .mcp
                    .discover_tools(&ai_cfg.mcp_servers, cancel_for_task.clone())
                    .await;
                if report.tools.len() > MCP_DYNAMIC_DISCOVERY_THRESHOLD {
                    tools.push(search_mcp_tools_definition());
                } else {
                    for spec in &report.tools {
                        tools.push(mcp_tool_to_openai_schema(spec));
                    }
                }
                let _ = tx.send(InternalEvent::McpDiscovered {
                    target,
                    run_id,
                    report,
                });
            }

            if cancel_for_task.load(Ordering::Relaxed) {
                let _ = tx.send(InternalEvent::LlmDone {
                    target,
                    run_id,
                    bubble_id,
                    auto_steps_used,
                    tools_downgraded,
                    agent_mode,
                    result: Err(LlmError::Cancelled),
                });
                return;
            }

            let req = LlmRequest {
                config: ai_cfg,
                system_prompt,
                messages: messages_snapshot,
                tools,
                max_tokens: None,
                temperature: None,
            };
            let mut stream = ports.llm.stream_turn(req, cancel_for_task.clone());
            let mut saw_done = false;
            while let Some(item) = stream.recv().await {
                match item {
                    Ok(LlmStreamItem::Delta(ev)) => {
                        let _ = tx.send(InternalEvent::LlmDelta {
                            target,
                            run_id,
                            bubble_id,
                            event: ev,
                        });
                    }
                    Ok(LlmStreamItem::Finished(out)) => {
                        saw_done = true;
                        let _ = tx.send(InternalEvent::LlmDone {
                            target,
                            run_id,
                            bubble_id,
                            auto_steps_used,
                            tools_downgraded,
                            agent_mode,
                            result: Ok(out),
                        });
                        break;
                    }
                    Err(err) => {
                        saw_done = true;
                        let _ = tx.send(InternalEvent::LlmDone {
                            target,
                            run_id,
                            bubble_id,
                            auto_steps_used,
                            tools_downgraded,
                            agent_mode,
                            result: Err(err),
                        });
                        break;
                    }
                }
            }
            if !saw_done {
                let _ = tx.send(InternalEvent::LlmDone {
                    target,
                    run_id,
                    bubble_id,
                    auto_steps_used,
                    tools_downgraded,
                    agent_mode,
                    result: Err(LlmError::Failed(
                        "AI 请求后台流意外中止，请重试。".to_string(),
                    )),
                });
            }
        });
    }

    pub(super) async fn handle_internal(&mut self, ev: InternalEvent) {
        match ev {
            InternalEvent::PromptHydrated {
                target,
                run_id,
                trimmed_prompt,
                wire_prompt,
                attached_screen,
                attachments,
                after_block,
                mode_label,
                is_inline,
            } => {
                self.finish_prompt_hydration(
                    target,
                    run_id,
                    trimmed_prompt,
                    wire_prompt,
                    attached_screen,
                    attachments,
                    after_block,
                    mode_label,
                    is_inline,
                );
            }

            InternalEvent::McpDiscovered {
                target,
                run_id,
                report,
            } => {
                if !self.is_current_run(target, run_id) {
                    return;
                }
                self.mcp_tools_cache = report.tools;
                self.mcp_tools_loaded = true;
                if let Some(sess) = self.sessions.get_mut(&target) {
                    for w in report.warnings {
                        sess.display_items.push(AgentDisplayItem::SystemNotice {
                            text: w,
                            is_error: false,
                        });
                    }
                }
                self.publish_snapshot(target, false, false);
            }

            InternalEvent::LlmDelta {
                target,
                run_id,
                bubble_id,
                event,
            } => {
                if !self.is_current_run(target, run_id) {
                    return;
                }
                if let Some(sess) = self.sessions.get_mut(&target) {
                    match event {
                        AiStreamEvent::Notice(notice) => {
                            sess.display_items.push(AgentDisplayItem::SystemNotice {
                                text: notice,
                                is_error: false,
                            });
                        }
                        AiStreamEvent::ReasoningDelta(delta) => {
                            let mut latest_line: Option<String> = None;
                            if let Some(AgentDisplayItem::AssistantBubble { reasoning, .. }) =
                                sess.display_items.iter_mut().rev().find(|it| {
                                    matches!(
                                        it,
                                        AgentDisplayItem::AssistantBubble { id, .. } if *id == bubble_id
                                    )
                                })
                            {
                                reasoning.push_str(&delta);
                                latest_line = extract_reasoning_preview_line(reasoning, 64);
                            }
                            if let Some(line) = latest_line
                                && let Some(run) = sess.active_run.as_mut()
                                && let ActiveRunPhase::StreamingLlm { status_preview, .. } =
                                    &mut run.phase
                            {
                                *status_preview = Some(line);
                            }
                        }
                        AiStreamEvent::ContentDelta(delta) => {
                            sess.note_ttft(now_epoch_ms());
                            if let Some(AgentDisplayItem::AssistantBubble { content, .. }) =
                                sess.display_items.iter_mut().rev().find(|it| {
                                    matches!(
                                        it,
                                        AgentDisplayItem::AssistantBubble { id, .. } if *id == bubble_id
                                    )
                                })
                            {
                                content.push_str(&delta);
                            }
                        }
                        AiStreamEvent::ToolCallStarted { name, .. } => {
                            if let Some(run) = sess.active_run.as_mut()
                                && let ActiveRunPhase::StreamingLlm { status_preview, .. } =
                                    &mut run.phase
                            {
                                *status_preview = Some(format!("准备调用 {name}..."));
                            }
                        }
                    }
                }
                let interval = self.config.tuning.stream_emit_interval;
                let should_emit = interval.is_zero()
                    || self
                        .last_stream_emit
                        .get(&target)
                        .is_none_or(|last| last.elapsed() >= interval);
                if should_emit {
                    self.last_stream_emit.insert(target, Instant::now());
                    self.publish_snapshot(target, true, false);
                }
            }

            InternalEvent::LlmDone {
                target,
                run_id,
                bubble_id,
                auto_steps_used,
                tools_downgraded,
                agent_mode,
                result,
            } => {
                if !self.is_current_run(target, run_id) {
                    return;
                }
                let mut next_queue: Option<ToolExecutionQueue> = None;
                if let Some(sess) = self.sessions.get_mut(&target) {
                    if let Some(pos) = sess.display_items.iter().rposition(|it| {
                        matches!(
                            it,
                            AgentDisplayItem::AssistantBubble { id, .. } if *id == bubble_id
                        )
                    }) {
                        let remove_empty = match &sess.display_items[pos] {
                            AgentDisplayItem::AssistantBubble {
                                content, reasoning, ..
                            } => content.trim().is_empty() && reasoning.trim().is_empty(),
                            _ => false,
                        };
                        if remove_empty {
                            sess.display_items.remove(pos);
                        } else if let AgentDisplayItem::AssistantBubble { streaming, .. } =
                            &mut sess.display_items[pos]
                        {
                            *streaming = false;
                        }
                    }

                    match result {
                        Ok(out) => {
                            sess.messages.push(ChatMessage::assistant(
                                out.content.clone(),
                                out.reasoning.clone(),
                                out.tool_calls.clone(),
                            ));
                            if out.tool_calls.is_empty() || tools_downgraded {
                                sess.active_run = None;
                                sess.finish_trace(now_epoch_ms(), "completed");
                                if agent_mode == AiAgentMode::Plan
                                    && !out.content.trim().is_empty()
                                {
                                    sess.pending_action =
                                        Some(PendingAgentAction::PlanApproval {
                                            plan_markdown: out.content.clone(),
                                        });
                                }
                            } else {
                                for tc in &out.tool_calls {
                                    let summary = summarize_tool_call(tc);
                                    sess.display_items.push(AgentDisplayItem::ToolStep {
                                        call_id: tc.id.clone(),
                                        name: tc.name.clone(),
                                        summary,
                                        status: ToolStepStatus::Running,
                                        output_preview: None,
                                        expanded: false,
                                    });
                                }
                                next_queue = Some(ToolExecutionQueue {
                                    run_id,
                                    auto_steps_used,
                                    tools_downgraded: out.tools_downgraded || tools_downgraded,
                                    pending_calls: out.tool_calls.into(),
                                    approved_current: false,
                                });
                            }
                        }
                        Err(LlmError::Cancelled) => {
                            sess.active_run = None;
                            sess.finish_trace(now_epoch_ms(), "cancelled");
                        }
                        Err(LlmError::Failed(err_msg)) => {
                            sess.active_run = None;
                            sess.finish_trace(now_epoch_ms(), "error");
                            sess.display_items.push(AgentDisplayItem::SystemNotice {
                                text: redact_sensitive_tokens(&err_msg),
                                is_error: true,
                            });
                        }
                    }
                }
                self.persist_session(target);
                if let Some(q) = next_queue {
                    self.publish_snapshot(target, true, false);
                    self.advance_agent_tool_queue(target, q).await;
                } else {
                    self.publish_snapshot(target, true, true);
                }
            }

            InternalEvent::SingleToolDone {
                target,
                run_id,
                call_id,
                call_name,
                output,
                status,
                queue,
                clear_busy_pane,
                split_inline_after_block,
                activated_mcp_tools,
            } => {
                if let Some(pid) = clear_busy_pane {
                    self.mark_pane_busy(pid, false);
                }
                if !self.is_current_run(target, run_id) {
                    return;
                }
                if let Some(sess) = self.sessions.get_mut(&target) {
                    for name in activated_mcp_tools {
                        sess.active_mcp_tools.insert(name);
                    }
                    if let Some(new_bid) = split_inline_after_block {
                        sess.split_inline_turn_after_command(new_bid, now_epoch_ms());
                    }
                }
                self.finish_single_tool_call(target, &call_id, &call_name, output, status, queue)
                    .await;
            }

            InternalEvent::ParallelBatchDone {
                target,
                run_id,
                results,
                mut queue,
            } => {
                if !self.is_current_run(target, run_id) {
                    return;
                }
                if let Some(sess) = self.sessions.get_mut(&target) {
                    for (call_id, call_name, mut output, status, broke, activated_mcp) in results {
                        for name in activated_mcp {
                            sess.active_mcp_tools.insert(name);
                        }
                        if broke {
                            queue.tools_downgraded = true;
                        }
                        if sess.loop_guard.take_repeat_warning(&call_id) {
                            output.push_str("\n\n[系统提示] 你已使用相同参数第 2 次调用该工具，请直接基于现有证据推进。");
                        }
                        if sess
                            .loop_guard
                            .record_outcome(&call_id, &call_name, status == ToolStepStatus::Error)
                        {
                            queue.tools_downgraded = true;
                        }
                        if let Some(tr) = sess.current_trace.as_mut() {
                            tr.tool_calls_total += 1;
                            if status == ToolStepStatus::Error {
                                tr.tool_errors += 1;
                            }
                        }
                        sess.update_tool_step(&call_id, status, Some(output.clone()));
                        sess.messages
                            .push(ChatMessage::tool(&call_id, &call_name, output));
                    }
                }
                self.persist_session(target);
                self.publish_snapshot(target, true, false);
                self.advance_agent_tool_queue(target, queue).await;
            }

            InternalEvent::GhostComputed {
                pane_id,
                seq,
                prefix,
                suggestion,
            } => {
                if self.ghost_seq.get(&pane_id).copied() != Some(seq) {
                    return;
                }
                if let Some(s) = suggestion {
                    let _ = self.event_tx.send(RuntimeEvent::GhostSuggestionReady {
                        pane_id,
                        prefix,
                        suggestion: s,
                    });
                }
            }

            InternalEvent::QuickFixComputed {
                pane_id,
                block_id,
                command,
            } => {
                if let Some(cmd) = command {
                    if let Ok(mut map) = self.shared.quick_fixes.write() {
                        if map.len() >= 256 && !map.contains_key(&(pane_id, block_id)) {
                            map.clear();
                        }
                        map.insert((pane_id, block_id), cmd.clone());
                    }
                    let _ = self.event_tx.send(RuntimeEvent::QuickFixReady {
                        pane_id,
                        block_id,
                        command: cmd,
                    });
                }
            }
        }
    }

    fn is_current_run(&self, target: AgentSessionTarget, run_id: u64) -> bool {
        self.sessions
            .get(&target)
            .and_then(|s| s.active_run.as_ref())
            .is_some_and(|r| r.run_id == run_id)
    }

}

fn build_live_terminal_evidence_pack(
    ws_state: &WorkspaceTerminalState,
    pane_id: PaneId,
    explicit_snippet: Option<&str>,
    include_live_screen: bool,
) -> Option<String> {
    let mut sections: Vec<String> = Vec::new();
    let cwd = resolve_pane_effective_cwd(ws_state, Some(pane_id))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "(未识别)".to_string());
    let shell_name = ws_state
        .pane(pane_id)
        .map(|p| p.shell.name.clone())
        .unwrap_or_else(|| "PowerShell".to_string());

    let cont_note = ws_state
        .screens
        .get(&pane_id)
        .and_then(|s| detect_shell_continuation_prompt(s));

    if let Some(cont) = cont_note {
        sections.push(format!(
            "⚠ 续行状态：当前终端正停留在多行续行等待 (>> )，上下文：`{cont}`"
        ));
    }

    if let Some(last_blk) = ws_state.blocks_for(pane_id).last() {
        let state_desc = match last_blk.summary.state {
            BlockState::Running => "运行中".to_string(),
            BlockState::Cancelled => "已中断".to_string(),
            BlockState::Completed { exit_code } => match exit_code {
                Some(code) => format!("退出码 {code}"),
                None => "已完成".to_string(),
            },
        };
        let tail_lines: Vec<String> = last_blk
            .lines
            .iter()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|l| l.plain_text())
            .collect();
        let tail_text = tail_lines.join("\n");
        let mut blk_sec = format!(
            "最近命令块：`{}`（{}，目录：{}）",
            last_blk.summary.command,
            state_desc,
            last_blk.summary.cwd.as_deref().unwrap_or(&cwd)
        );
        if !tail_text.trim().is_empty() {
            blk_sec.push_str("\n```\n");
            blk_sec.push_str(&truncate_tool_output(&tail_text, 16, 1536));
            blk_sec.push_str("\n```");
        }
        sections.push(blk_sec);
    }

    if let Some(snippet) = explicit_snippet.filter(|s| !s.trim().is_empty()) {
        sections.push(format!(
            "报错/选中片段：\n```\n{}\n```",
            truncate_tool_output(snippet, 40, 2560)
        ));
    } else if include_live_screen
        && let Some(screen_text) = ws_state
            .screens
            .get(&pane_id)
            .map(|s| extract_screen_text(&s.rows_data, 25))
            .filter(|s| !s.trim().is_empty())
    {
        sections.push(format!(
            "终端近期屏幕输出：\n```\n{}\n```",
            truncate_tool_output(&screen_text, 30, 2048)
        ));
    }

    if sections.is_empty() {
        return None;
    }
    Some(format!(
        "【Host 自动附带终端现场 · 分屏 #{} · {} · 目录 {}】\n{}",
        pane_id.short(),
        shell_name,
        cwd,
        sections.join("\n")
    ))
}
