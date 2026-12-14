//! Tool queue scheduling, parallel read-only batching, direct/pane command waiting,
//! file patch application, and process control execution.

use crate::ai::{ChatMessage, ToolCall, extract_screen_text, truncate_tool_output};
use crate::ai_runtime::RuntimeEvent;
use crate::ai_runtime::actor::{AgentActor, InternalEvent};
use crate::ai_runtime::ports::{TerminalEvent, WorkspaceTerminalState};
use crate::ai_runtime::session::{
    ActiveAgentRun, ActiveRunPhase, AgentDisplayItem, AgentSessionTarget, CommandInterruptKind,
    CommandWaitMode, PendingAgentAction, ToolExecutionQueue, ToolLoopVerdict, ToolStepStatus,
    extract_incremental_pane_output,
};
use crate::ai_runtime::tools::{
    PrepareContext, PreparedTool, ReadOnlyJob, prepare_tool_call, resolve_pane_effective_cwd,
    summarize_tool_call,
};
use crate::ai_tools::{
    DirectCommandResult, MAX_TOOL_OUTPUT_BYTES, MAX_TOOL_READ_LINES, PreparedFilePatch,
    apply_prepared_patch, execute_direct_shell_command, is_readonly_tool_name,
    wrap_cmd_completion_command,
};
use crate::config::AiAgentMode;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use wmux_protocol::model::{BlockId, PaneId};

impl AgentActor {
    pub(super) async fn advance_agent_tool_queue(
        &mut self,
        target: AgentSessionTarget,
        mut queue: ToolExecutionQueue,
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
        let default_pane = self.resolve_target_pane(target, &ws_state);
        let ws_root_buf = resolve_pane_effective_cwd(&ws_state, default_pane);
        let agent_mode = self.effective_agent_mode(target);
        let max_steps = self.max_auto_steps_for_mode(agent_mode);

        // 1. Hard Host-level step budget enforcement.
        if queue.auto_steps_used >= max_steps {
            if let Some(sess) = self.sessions.get_mut(&target) {
                while let Some(rem) = queue.pending_calls.pop_front() {
                    sess.update_tool_step(
                        &rem.id,
                        ToolStepStatus::Rejected,
                        Some(format!("已达本轮 {max_steps} 步上限，停止调用")),
                    );
                    sess.messages.push(ChatMessage::tool(
                        rem.id,
                        rem.name,
                        format!(
                            "已达本轮 {max_steps} 步上限，Host 已锁定工具。请直接基于已有信息用精炼中文给出当前结论、已确认事实与下一步建议。"
                        ),
                    ));
                }
                sess.display_items.push(AgentDisplayItem::SystemNotice {
                    text: format!(
                        "⏹ 已达本轮步数上限（{}/{} 步），已停止调用工具并汇总当前结论。",
                        queue.auto_steps_used, max_steps
                    ),
                    is_error: false,
                });
            }
            self.start_agent_llm_step(target, queue.auto_steps_used, true, None);
            return;
        }

        // 2. If queue is empty, proceed to next LLM step.
        if queue.pending_calls.is_empty() {
            self.start_agent_llm_step(target, queue.auto_steps_used, queue.tools_downgraded, None);
            return;
        }

        // 3. Defense-in-depth Host guard for read-only Diagnose/Plan modes.
        if matches!(agent_mode, AiAgentMode::Diagnose | AiAgentMode::Plan)
            && !is_readonly_tool_name(&queue.pending_calls[0].name)
        {
            let call = queue.pending_calls.pop_front().expect("checked non-empty");
            queue.tools_downgraded = true;
            if let Some(sess) = self.sessions.get_mut(&target) {
                sess.update_tool_step(
                    &call.id,
                    ToolStepStatus::Rejected,
                    Some("诊断/问答模式禁止执行命令或修改文件".to_string()),
                );
                sess.messages.push(ChatMessage::tool(
                    call.id,
                    call.name,
                    "当前为「诊断/问答」只读模式，Host 已拦截该执行类工具。请直接基于现场给出原因分析和可点击运行的命令代码块。".to_string(),
                ));
                while let Some(rem) = queue.pending_calls.pop_front() {
                    sess.update_tool_step(&rem.id, ToolStepStatus::Rejected, None);
                    sess.messages.push(ChatMessage::tool(
                        rem.id,
                        rem.name,
                        "诊断/问答模式已拦截执行类调用，跳过后续工具并直接文字作答。".to_string(),
                    ));
                }
            }
            self.start_agent_llm_step(target, queue.auto_steps_used, true, None);
            return;
        }

        let busy_panes = self.busy_panes_snapshot();
        let remaining_steps = max_steps.saturating_sub(queue.auto_steps_used);

        // 4. Unified two-phase parallel batch detection: peek consecutive read-only jobs
        //    using the SAME `prepare_tool_call` function (includes `search_symbols` & `search_mcp_tools`!).
        if !queue.approved_current && queue.pending_calls.len() >= 2 && remaining_steps >= 2 {
            let max_batch = remaining_steps.min(self.config.tuning.max_parallel_readonly_tools);
            let ctx = PrepareContext {
                ws_state: &ws_state,
                default_pane,
                ws_root: ws_root_buf.as_deref(),
                busy_panes: &busy_panes,
                ai_config: &self.config.ai,
                mcp_tools_cache: &self.mcp_tools_cache,
                was_approved: false,
            };
            let mut batch: Vec<ReadOnlyJob> = Vec::new();
            for call in &queue.pending_calls {
                if batch.len() >= max_batch {
                    break;
                }
                if matches!(agent_mode, AiAgentMode::Diagnose | AiAgentMode::Plan)
                    && !is_readonly_tool_name(&call.name)
                {
                    break;
                }
                match prepare_tool_call(call.clone(), &ctx) {
                    PreparedTool::ReadOnly(job) => batch.push(job),
                    _ => break,
                }
            }
            if batch.len() >= 2 {
                self.dispatch_parallel_readonly_batch(target, batch, queue);
                return;
            }
        }

        // 5. Pop front tool call & run TurnToolLoopGuard.
        let call = queue.pending_calls.pop_front().expect("checked non-empty");
        let was_approved = queue.approved_current;
        queue.approved_current = false;

        if !was_approved {
            let verdict = self
                .sessions
                .get_mut(&target)
                .map(|sess| {
                    sess.loop_guard
                        .check_before_execute(&call.id, &call.name, &call.arguments)
                })
                .unwrap_or(ToolLoopVerdict::Allow);
            if let ToolLoopVerdict::CircuitBreak { count, .. } = verdict {
                queue.auto_steps_used += 1;
                queue.tools_downgraded = true;
                if let Some(sess) = self.sessions.get_mut(&target)
                    && let Some(tr) = sess.current_trace.as_mut()
                {
                    tr.loop_circuit_breaks += 1;
                }
                let msg = format!(
                    "[防死循环熔断] 工具 `{}` 已使用完全相同的参数连续/重复触发第 {count} 次，系统已阻止继续重复调用。请立即停止调用工具，直接基于已有诊断结果向用户说明根因与可执行修复步骤。",
                    call.name
                );
                Box::pin(self.finish_single_tool_call(
                    target,
                    &call.id,
                    &call.name,
                    msg,
                    ToolStepStatus::Error,
                    queue,
                ))
                .await;
                return;
            }
        }

        // 6. Phase 1: Prepare tool call.
        let ctx = PrepareContext {
            ws_state: &ws_state,
            default_pane,
            ws_root: ws_root_buf.as_deref(),
            busy_panes: &busy_panes,
            ai_config: &self.config.ai,
            mcp_tools_cache: &self.mcp_tools_cache,
            was_approved,
        };
        let prepared = prepare_tool_call(call, &ctx);

        // 7. Phase 2: Execute prepared tool call (or pause for user approval).
        match prepared {
            PreparedTool::Immediate {
                call,
                output,
                status,
            } => {
                queue.auto_steps_used += 1;
                Box::pin(self.finish_single_tool_call(
                    target, &call.id, &call.name, output, status, queue,
                ))
                .await;
            }

            PreparedTool::RequiresApproval {
                call,
                target: approval_target,
            } => {
                let cid = call.id.clone();
                queue.pending_calls.push_front(call);
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.active_run = None;
                    sess.update_tool_step(&cid, ToolStepStatus::AwaitingApproval, None);
                    sess.pending_action = Some(PendingAgentAction::Approval {
                        call_id: cid,
                        target: approval_target,
                        queue,
                    });
                }
                self.persist_session(target);
                self.publish_snapshot(target, true, true);
            }

            PreparedTool::ReadOnly(ReadOnlyJob::Instant {
                call,
                output,
                status,
                activated_mcp_tools,
            }) => {
                queue.auto_steps_used += 1;
                if let Some(sess) = self.sessions.get_mut(&target) {
                    for name in activated_mcp_tools {
                        sess.active_mcp_tools.insert(name);
                    }
                }
                Box::pin(self.finish_single_tool_call(
                    target, &call.id, &call.name, output, status, queue,
                ))
                .await;
            }

            PreparedTool::ReadOnly(job) => {
                queue.auto_steps_used += 1;
                let tool_run_id = queue.run_id;
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel_for_task = cancel_flag.clone();
                let summary = format!("{} {}", job.call().name, summarize_tool_call(job.call()));
                let call_id_ref = job.call().id.clone();
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.update_tool_step(&call_id_ref, ToolStepStatus::Running, None);
                    sess.active_run = Some(ActiveAgentRun {
                        run_id: tool_run_id,
                        cancel_flag,
                        phase: ActiveRunPhase::RunningTools {
                            summary,
                            step: queue.auto_steps_used,
                            max_steps,
                        },
                    });
                }
                self.publish_snapshot(target, false, false);

                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    if cancel_for_task.load(Ordering::Relaxed) {
                        return;
                    }
                    let (cid, cname, out, st, activated) =
                        tokio::task::spawn_blocking(move || job.run_blocking())
                            .await
                            .unwrap_or_else(|_| {
                                (
                                    call_id_ref,
                                    "tool".to_string(),
                                    "本地工具执行异常中断".to_string(),
                                    ToolStepStatus::Error,
                                    Vec::new(),
                                )
                            });
                    if cancel_for_task.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = tx.send(InternalEvent::SingleToolDone {
                        target,
                        run_id: tool_run_id,
                        call_id: cid,
                        call_name: cname,
                        output: out,
                        status: st,
                        queue,
                        clear_busy_pane: None,
                        split_inline_after_block: None,
                        activated_mcp_tools: activated,
                    });
                });
            }

            PreparedTool::WritePatch { call, patch } => {
                queue.auto_steps_used += 1;
                self.apply_write_patch_now(target, &call.id, &call.name, &patch, queue)
                    .await;
            }

            PreparedTool::ProcessControl {
                call,
                pane_id,
                force,
                block_id,
                is_restart,
            } => {
                queue.auto_steps_used += 1;
                self.execute_process_control_now(
                    target, &call.id, &call.name, pane_id, force, block_id, is_restart, queue,
                )
                .await;
            }

            PreparedTool::CapturePane {
                call,
                pane_id,
                lines,
                fallback_text,
            } => {
                queue.auto_steps_used += 1;
                let tool_run_id = queue.run_id;
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel_for_task = cancel_flag.clone();
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.update_tool_step(&call.id, ToolStepStatus::Running, None);
                    sess.active_run = Some(ActiveAgentRun {
                        run_id: tool_run_id,
                        cancel_flag,
                        phase: ActiveRunPhase::RunningTools {
                            summary: format!("捕获分屏 #{} 屏幕输出", pane_id.short()),
                            step: queue.auto_steps_used,
                            max_steps,
                        },
                    });
                }
                self.publish_snapshot(target, false, false);

                let ports = self.ports.clone();
                let tx = self.internal_tx.clone();
                let cid = call.id.clone();
                let cname = call.name.clone();
                tokio::spawn(async move {
                    if cancel_for_task.load(Ordering::Relaxed) {
                        return;
                    }
                    let captured = tokio::time::timeout(
                        Duration::from_millis(1200),
                        ports.terminal.capture_pane(pane_id, lines),
                    )
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or(fallback_text);
                    if cancel_for_task.load(Ordering::Relaxed) {
                        return;
                    }
                    let formatted = if captured.trim().is_empty() {
                        format!("分屏 #{} 当前屏幕为空。", pane_id.short())
                    } else {
                        truncate_tool_output(&captured, lines, MAX_TOOL_OUTPUT_BYTES)
                    };
                    let _ = tx.send(InternalEvent::SingleToolDone {
                        target,
                        run_id: tool_run_id,
                        call_id: cid,
                        call_name: cname,
                        output: formatted,
                        status: ToolStepStatus::Completed,
                        queue,
                        clear_busy_pane: None,
                        split_inline_after_block: None,
                        activated_mcp_tools: Vec::new(),
                    });
                });
            }

            PreparedTool::SplitPane {
                call,
                base_pane_id,
                axis,
                cwd,
            } => {
                queue.auto_steps_used += 1;
                let tool_run_id = queue.run_id;
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let cancel_for_task = cancel_flag.clone();
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.update_tool_step(&call.id, ToolStepStatus::Running, None);
                    sess.active_run = Some(ActiveAgentRun {
                        run_id: tool_run_id,
                        cancel_flag,
                        phase: ActiveRunPhase::RunningTools {
                            summary: format!("新建分屏（基于 #{}）", base_pane_id.short()),
                            step: queue.auto_steps_used,
                            max_steps,
                        },
                    });
                }
                self.publish_snapshot(target, false, false);

                let ports = self.ports.clone();
                let settle = self.config.tuning.split_pane_settle_delay;
                let tx = self.internal_tx.clone();
                let cid = call.id.clone();
                let cname = call.name.clone();
                tokio::spawn(async move {
                    if cancel_for_task.load(Ordering::Relaxed) {
                        return;
                    }
                    let created = tokio::time::timeout(
                        Duration::from_millis(3000),
                        ports.terminal.split_pane(base_pane_id, axis, cwd),
                    )
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                    if !settle.is_zero() && !cancel_for_task.load(Ordering::Relaxed) {
                        tokio::time::sleep(settle).await;
                    }
                    if cancel_for_task.load(Ordering::Relaxed) {
                        return;
                    }
                    let (st, msg) = match created {
                        Some(pane) => (
                            ToolStepStatus::Completed,
                            format!(
                                "已成功新建分屏：pane_id={} (短ID: {}) | Shell: {} | 目录: {}",
                                pane.id,
                                pane.id.short(),
                                pane.shell.name,
                                pane.cwd.as_deref().unwrap_or("~")
                            ),
                        ),
                        None => (
                            ToolStepStatus::Error,
                            "新建分屏等待超时，请调用 list_panes 检查当前分屏状态".to_string(),
                        ),
                    };
                    let _ = tx.send(InternalEvent::SingleToolDone {
                        target,
                        run_id: tool_run_id,
                        call_id: cid,
                        call_name: cname,
                        output: msg,
                        status: st,
                        queue,
                        clear_busy_pane: None,
                        split_inline_after_block: None,
                        activated_mcp_tools: Vec::new(),
                    });
                });
            }

            PreparedTool::RunDirectCommand {
                call,
                pane_id,
                command,
                cwd,
                shell,
            } => {
                queue.auto_steps_used += 1;
                self.execute_approved_direct_command(target, call, pane_id, command, cwd, shell, queue);
            }

            PreparedTool::RunPaneCommand {
                call,
                pane_id,
                command,
                wait_mode,
                shell_id,
            } => {
                queue.auto_steps_used += 1;
                self.execute_approved_pane_command(
                    target, call, pane_id, command, wait_mode, shell_id, &ws_state, queue,
                );
            }

            PreparedTool::McpCall {
                call,
                server,
                tool_name,
                args,
            } => {
                queue.auto_steps_used += 1;
                let tool_run_id = queue.run_id;
                let cancel_flag = Arc::new(AtomicBool::new(false));
                let summary = format!("MCP {}::{}", server.name, tool_name);
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.update_tool_step(&call.id, ToolStepStatus::Running, None);
                    sess.active_run = Some(ActiveAgentRun {
                        run_id: tool_run_id,
                        cancel_flag: cancel_flag.clone(),
                        phase: ActiveRunPhase::RunningTools {
                            summary,
                            step: queue.auto_steps_used,
                            max_steps,
                        },
                    });
                }
                self.publish_snapshot(target, false, false);

                let ports = self.ports.clone();
                let tx = self.internal_tx.clone();
                let cid = call.id.clone();
                let cname = call.name.clone();
                tokio::spawn(async move {
                    let (status, output) = match ports
                        .mcp
                        .call_tool(&server, &tool_name, args, cancel_flag)
                        .await
                    {
                        Ok(reply) => (ToolStepStatus::Completed, reply),
                        Err(err) => (ToolStepStatus::Error, format!("MCP 工具执行失败: {err}")),
                    };
                    let _ = tx.send(InternalEvent::SingleToolDone {
                        target,
                        run_id: tool_run_id,
                        call_id: cid,
                        call_name: cname,
                        output,
                        status,
                        queue,
                        clear_busy_pane: None,
                        split_inline_after_block: None,
                        activated_mcp_tools: Vec::new(),
                    });
                });
            }
        }
    }

    fn dispatch_parallel_readonly_batch(
        &mut self,
        target: AgentSessionTarget,
        batch: Vec<ReadOnlyJob>,
        mut queue: ToolExecutionQueue,
    ) {
        let batch_len = batch.len();
        for _ in 0..batch_len {
            queue.pending_calls.pop_front();
        }
        queue.auto_steps_used += batch_len;
        let tool_run_id = queue.run_id;
        let max_steps = self.max_auto_steps_for_mode(self.effective_agent_mode(target));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_for_task = cancel_flag.clone();

        let mut circuit_breaks: Vec<Option<usize>> = Vec::with_capacity(batch_len);
        if let Some(sess) = self.sessions.get_mut(&target) {
            if let Some(tr) = sess.current_trace.as_mut() {
                tr.parallel_batches += 1;
            }
            for job in &batch {
                let c = job.call();
                let cb = match sess
                    .loop_guard
                    .check_before_execute(&c.id, &c.name, &c.arguments)
                {
                    ToolLoopVerdict::CircuitBreak { count, .. } => {
                        if let Some(tr) = sess.current_trace.as_mut() {
                            tr.loop_circuit_breaks += 1;
                        }
                        Some(count)
                    }
                    _ => None,
                };
                circuit_breaks.push(cb);
                sess.update_tool_step(&c.id, ToolStepStatus::Running, None);
            }
            sess.active_run = Some(ActiveAgentRun {
                run_id: tool_run_id,
                cancel_flag,
                phase: ActiveRunPhase::RunningTools {
                    summary: format!("并行执行 {batch_len} 个只读工具"),
                    step: queue.auto_steps_used,
                    max_steps,
                },
            });
        } else {
            circuit_breaks.resize(batch_len, None);
        }
        self.publish_snapshot(target, false, false);

        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let mut set = tokio::task::JoinSet::new();
            for (idx, (job, cb)) in batch.into_iter().zip(circuit_breaks).enumerate() {
                let cflag = cancel_for_task.clone();
                set.spawn(async move {
                    if cflag.load(Ordering::Relaxed) {
                        let c = job.call();
                        return (
                            idx,
                            c.id.clone(),
                            c.name.clone(),
                            "已取消".to_string(),
                            ToolStepStatus::Rejected,
                            false,
                            Vec::new(),
                        );
                    }
                    if let Some(cnt) = cb {
                        let c = job.call();
                        let msg = format!(
                            "[防死循环熔断] 工具 `{}` 已使用完全相同的参数重复触发第 {cnt} 次，已阻止继续重复调用。",
                            c.name
                        );
                        return (
                            idx,
                            c.id.clone(),
                            c.name.clone(),
                            msg,
                            ToolStepStatus::Error,
                            true,
                            Vec::new(),
                        );
                    }
                    let (cid, cname, out, st, activated) =
                        tokio::task::spawn_blocking(move || job.run_blocking())
                            .await
                            .unwrap_or_else(|_| {
                                (
                                    String::new(),
                                    "tool".to_string(),
                                    "并发只读工具线程异常中断".to_string(),
                                    ToolStepStatus::Error,
                                    Vec::new(),
                                )
                            });
                    (idx, cid, cname, out, st, false, activated)
                });
            }
            type BatchOutcome = (usize, String, String, String, ToolStepStatus, bool, Vec<String>);
            let mut ordered: Vec<BatchOutcome> = Vec::with_capacity(batch_len);
            while let Some(res) = set.join_next().await {
                if let Ok(item) = res {
                    ordered.push(item);
                }
            }
            if cancel_for_task.load(Ordering::Relaxed) {
                return;
            }
            ordered.sort_by_key(|item| item.0);
            let results = ordered
                .into_iter()
                .map(|(_, cid, cname, out, st, broke, act)| (cid, cname, out, st, broke, act))
                .collect();
            let _ = tx.send(InternalEvent::ParallelBatchDone {
                target,
                run_id: tool_run_id,
                results,
                queue,
            });
        });
    }

    pub(super) async fn apply_write_patch_now(
        &mut self,
        target: AgentSessionTarget,
        call_id: &str,
        tool_name: &str,
        patch: &PreparedFilePatch,
        queue: ToolExecutionQueue,
    ) {
        let patch_owned = patch.clone();
        let added = patch.added_lines;
        let removed = patch.removed_lines;
        let path_disp = patch.path.display().to_string();
        let res = tokio::task::spawn_blocking(move || apply_prepared_patch(&patch_owned))
            .await
            .unwrap_or_else(|e| Err(format!("patch worker failed: {e}")));

        let (status, msg) = match res {
            Ok(undo_entry) => {
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.push_undo(undo_entry);
                    sess.loop_guard.invalidate_readonly_counts();
                }
                let _ = self.event_tx.send(RuntimeEvent::Toast {
                    message: format!("✓ 已写入 {path_disp} (+{added} / -{removed})"),
                });
                (
                    ToolStepStatus::Completed,
                    format!(
                        "已写入 `{path_disp}`（+{added} 行 / -{removed} 行，已加入 AI 撤回栈）。"
                    ),
                )
            }
            Err(err) => {
                if err.starts_with("审批失效：") {
                    if let Some(sess) = self.sessions.get_mut(&target)
                        && let Some(tr) = sess.current_trace.as_mut()
                    {
                        tr.approval_freshness_rejects += 1;
                    }
                    let _ = self.event_tx.send(RuntimeEvent::Toast {
                        message: err.clone(),
                    });
                    (ToolStepStatus::Error, err)
                } else {
                    (ToolStepStatus::Error, format!("写入文件失败: {err}"))
                }
            }
        };
        Box::pin(self.finish_single_tool_call(target, call_id, tool_name, msg, status, queue))
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_process_control_now(
        &mut self,
        target: AgentSessionTarget,
        call_id: &str,
        tool_name: &str,
        pane_id: PaneId,
        force: bool,
        block_id: Option<BlockId>,
        is_restart: bool,
        queue: ToolExecutionQueue,
    ) {
        let (status, msg) = if is_restart {
            match self.ports.terminal.restart_pane_block(pane_id, block_id).await {
                Ok(()) => (
                    ToolStepStatus::Completed,
                    format!(
                        "已触发重启分屏 #{} 的命令块{}。",
                        pane_id.short(),
                        block_id.map(|b| format!(" #{b}")).unwrap_or_default()
                    ),
                ),
                Err(err) => (
                    ToolStepStatus::Error,
                    format!("重启分屏 #{} 命令块失败：{err}", pane_id.short()),
                ),
            }
        } else {
            match self.ports.terminal.stop_pane_process(pane_id, force).await {
                Ok(()) => (
                    ToolStepStatus::Completed,
                    format!(
                        "已对分屏 #{} 执行{}。",
                        pane_id.short(),
                        if force {
                            "强杀业务子进程树（保留 Shell）"
                        } else {
                            "优雅停止 (Ctrl+C)"
                        }
                    ),
                ),
                Err(err) => (
                    ToolStepStatus::Error,
                    format!("停止分屏 #{} 进程失败：{err}", pane_id.short()),
                ),
            }
        };
        Box::pin(self.finish_single_tool_call(target, call_id, tool_name, msg, status, queue))
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_approved_direct_command(
        &mut self,
        target: AgentSessionTarget,
        call: ToolCall,
        pane_id: PaneId,
        command: String,
        cwd: Option<PathBuf>,
        shell: Option<wmux_protocol::model::ShellProfile>,
        queue: ToolExecutionQueue,
    ) {
        let (interrupt_tx, interrupt_rx) = oneshot::channel::<CommandInterruptKind>();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_for_bg = cancel_flag.clone();
        let run_id = queue.run_id;
        let max_steps = self.max_auto_steps_for_mode(self.effective_agent_mode(target));
        let timeout_ms = self.config.tuning.direct_shell_timeout_ms;

        if let Some(sess) = self.sessions.get_mut(&target) {
            sess.update_tool_step(&call.id, ToolStepStatus::Running, None);
            sess.active_run = Some(ActiveAgentRun {
                run_id,
                cancel_flag: cancel_flag.clone(),
                phase: ActiveRunPhase::WaitingCommand {
                    pane_id,
                    is_direct: true,
                    command: command.clone(),
                    wait_mode: CommandWaitMode::Completion,
                    step: queue.auto_steps_used,
                    max_steps,
                    interrupt_tx: Some(interrupt_tx),
                },
            });
        }
        self.publish_snapshot(target, false, false);

        let tx = self.internal_tx.clone();
        let cid = call.id.clone();
        let cname = call.name.clone();
        tokio::spawn(async move {
            let mut handle = tokio::task::spawn_blocking(move || {
                execute_direct_shell_command(
                    &command,
                    cwd.as_deref(),
                    shell.as_ref(),
                    timeout_ms,
                    Some(&cancel_for_bg),
                )
            });

            let mut interrupted_by: Option<CommandInterruptKind> = None;
            let result_opt: Option<DirectCommandResult> = tokio::select! {
                res = &mut handle => res.ok(),
                Ok(kind) = interrupt_rx => {
                    interrupted_by = Some(kind);
                    cancel_flag.store(true, Ordering::Relaxed);
                    handle.await.ok()
                }
            };

            let (status, reply) = match result_opt {
                None => (
                    ToolStepStatus::Error,
                    "直接执行命令后台线程异常中断。".to_string(),
                ),
                Some(res) => {
                    if let Some(err) = res.spawn_error {
                        (ToolStepStatus::Error, err)
                    } else {
                        let mut body_parts = Vec::new();
                        if !res.stdout.trim().is_empty() {
                            body_parts.push(res.stdout.trim_end().to_string());
                        }
                        if !res.stderr.trim().is_empty() {
                            body_parts.push(format!("[stderr]\n{}", res.stderr.trim_end()));
                        }
                        let combined = if body_parts.is_empty() {
                            "(无标准输出)".to_string()
                        } else {
                            truncate_tool_output(
                                &body_parts.join("\n"),
                                MAX_TOOL_READ_LINES,
                                MAX_TOOL_OUTPUT_BYTES,
                            )
                        };
                        let cwd_note = res
                            .executed_cwd
                            .as_deref()
                            .map(|d| format!("，目录：{d}"))
                            .unwrap_or_default();

                        if res.cancelled || interrupted_by.is_some() {
                            (
                                ToolStepStatus::Rejected,
                                format!("已中止命令直接执行{cwd_note}。已捕获输出：\n{combined}"),
                            )
                        } else if res.timed_out {
                            (
                                ToolStepStatus::Error,
                                format!(
                                    "命令直接执行已超时并终止{cwd_note}。已捕获输出：\n{combined}"
                                ),
                            )
                        } else {
                            let code = res.exit_code.unwrap_or(-1);
                            let st = if code == 0 {
                                ToolStepStatus::Completed
                            } else {
                                ToolStepStatus::Error
                            };
                            (
                                st,
                                format!("命令直接执行结束（exit_code={code}{cwd_note}）：\n{combined}"),
                            )
                        }
                    }
                }
            };

            let _ = tx.send(InternalEvent::SingleToolDone {
                target,
                run_id,
                call_id: cid,
                call_name: cname,
                output: reply,
                status,
                queue,
                clear_busy_pane: None,
                split_inline_after_block: None,
                activated_mcp_tools: Vec::new(),
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_approved_pane_command(
        &mut self,
        target: AgentSessionTarget,
        call: ToolCall,
        pane_id: PaneId,
        command: String,
        wait_mode: CommandWaitMode,
        shell_id: String,
        ws_state: &WorkspaceTerminalState,
        queue: ToolExecutionQueue,
    ) {
        let before_latest_block_id = ws_state.latest_block_id(pane_id);
        let visible_before = ws_state
            .screens
            .get(&pane_id)
            .map(|s| extract_screen_text(&s.rows_data, 120))
            .unwrap_or_default();
        let has_osc133_hook = matches!(shell_id.as_str(), "pwsh" | "powershell" | "git-bash");
        let wire_command = if shell_id == "cmd" && wait_mode == CommandWaitMode::Completion {
            wrap_cmd_completion_command(&command)
        } else {
            command.clone()
        };

        let (interrupt_tx, mut interrupt_rx) = oneshot::channel::<CommandInterruptKind>();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let run_id = queue.run_id;
        let max_steps = self.max_auto_steps_for_mode(self.effective_agent_mode(target));

        if let Some(sess) = self.sessions.get_mut(&target) {
            sess.update_tool_step(&call.id, ToolStepStatus::Running, None);
            sess.active_run = Some(ActiveAgentRun {
                run_id,
                cancel_flag,
                phase: ActiveRunPhase::WaitingCommand {
                    pane_id,
                    is_direct: false,
                    command: command.clone(),
                    wait_mode,
                    step: queue.auto_steps_used,
                    max_steps,
                    interrupt_tx: Some(interrupt_tx),
                },
            });
        }
        self.mark_pane_busy(pane_id, true);
        self.publish_snapshot(target, false, false);

        let ports = self.ports.clone();
        let tuning = self.config.tuning.clone();
        let tx = self.internal_tx.clone();
        let ws_id = target.ws_id();
        let cid = call.id.clone();
        let cname = call.name.clone();

        tokio::spawn(async move {
            // 1. Capture pre-command snapshot.
            let before_snapshot = tokio::time::timeout(
                Duration::from_millis(250),
                ports.terminal.capture_pane(pane_id, 140),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_else(|| visible_before.clone());

            // 2. Subscribe-before-send invariant (zero race with fast commands!).
            let mut term_rx = ports.terminal.subscribe_events();

            let mut wire_bytes = wire_command
                .replace("\r\n", "\r")
                .replace('\n', "\r")
                .into_bytes();
            wire_bytes.push(b'\r');
            if let Err(err) = ports.terminal.send_input(pane_id, wire_bytes).await {
                let _ = tx.send(InternalEvent::SingleToolDone {
                    target,
                    run_id,
                    call_id: cid,
                    call_name: cname,
                    output: format!("向分屏 #{} 发送命令失败：{err}", pane_id.short()),
                    status: ToolStepStatus::Error,
                    queue,
                    clear_busy_pane: Some(pane_id),
                    split_inline_after_block: None,
                    activated_mcp_tools: Vec::new(),
                });
                return;
            }

            let max_wait = match wait_mode {
                CommandWaitMode::Startup => tuning.startup_observe_window,
                CommandWaitMode::Completion => tuning.pane_command_timeout,
            };
            let fallback_after = if has_osc133_hook {
                Duration::from_millis(3_000)
            } else {
                Duration::from_millis(600)
            };

            enum WaitOutcome {
                Finished(Option<i32>),
                StartupObserved,
                TimedOut,
                Interrupted(CommandInterruptKind),
            }

            let deadline = tokio::time::Instant::now() + max_wait;
            let started = tokio::time::Instant::now();
            let mut fallback_tick = tokio::time::interval(Duration::from_millis(200));
            fallback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            let mut last_seen_screen = visible_before;
            let mut stable_ms = 0u64;
            let mut saw_screen_change = false;
            let mut last_prompt_ready = false;

            let outcome = loop {
                tokio::select! {
                    Ok(kind) = &mut interrupt_rx => {
                        if kind == CommandInterruptKind::SendCtrlC {
                            let _ = ports.terminal.send_input(pane_id, vec![0x03]).await;
                        }
                        break WaitOutcome::Interrupted(kind);
                    }
                    ev = term_rx.recv() => {
                        match ev {
                            Ok(TerminalEvent::CommandFinished { pane_id: pid, exit_code }) if pid == pane_id => {
                                if !tuning.pane_command_settle_delay.is_zero() {
                                    tokio::time::sleep(tuning.pane_command_settle_delay).await;
                                }
                                break WaitOutcome::Finished(exit_code);
                            }
                            Ok(TerminalEvent::PaneClosed { pane_id: pid }) if pid == pane_id => {
                                break WaitOutcome::Finished(None);
                            }
                            _ => {}
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        break match wait_mode {
                            CommandWaitMode::Startup => WaitOutcome::StartupObserved,
                            CommandWaitMode::Completion => WaitOutcome::TimedOut,
                        };
                    }
                    _ = fallback_tick.tick(), if wait_mode == CommandWaitMode::Completion && started.elapsed() >= fallback_after => {
                        if let Ok(snap) = ports.terminal.workspace_snapshot(ws_id)
                            && let Some(scr) = snap.screens.get(&pane_id)
                        {
                            let txt = extract_screen_text(&scr.rows_data, 120);
                            let cur_r = (scr.cursor.row as usize)
                                .min(scr.rows_data.len().saturating_sub(1));
                            let cur_line = scr
                                .rows_data
                                .get(cur_r)
                                .map(|r| {
                                    r.iter()
                                        .filter(|c| !c.flags.wide_spacer)
                                        .map(|c| if c.ch == '\0' { ' ' } else { c.ch })
                                        .collect::<String>()
                                })
                                .unwrap_or_default();
                            let trimmed_cur = cur_line.trim();
                            last_prompt_ready = !trimmed_cur.is_empty()
                                && ['>', '$', '#', '%', '❯', '➜', 'λ', '›']
                                    .iter()
                                    .any(|ch| trimmed_cur.ends_with(*ch));
                            if txt != last_seen_screen {
                                saw_screen_change = true;
                                last_seen_screen = txt;
                                stable_ms = 0;
                            } else if saw_screen_change {
                                stable_ms += 200;
                                if stable_ms >= 1_000 && last_prompt_ready {
                                    break WaitOutcome::Finished(None);
                                }
                            }
                        }
                    }
                }
            };

            let captured_opt = tokio::time::timeout(
                Duration::from_millis(800),
                ports.terminal.capture_pane(pane_id, 140),
            )
            .await
            .ok()
            .and_then(|r| r.ok());

            let post_ws = ports.terminal.workspace_snapshot(ws_id).ok();
            let after_text = captured_opt.unwrap_or_else(|| {
                post_ws
                    .as_ref()
                    .and_then(|s| s.screens.get(&pane_id))
                    .map(|s| extract_screen_text(&s.rows_data, 120))
                    .unwrap_or_default()
            });
            let delta_out = extract_incremental_pane_output(&before_snapshot, &after_text);
            let clipped =
                truncate_tool_output(&delta_out, MAX_TOOL_READ_LINES, MAX_TOOL_OUTPUT_BYTES);

            let (clear_busy, step_status, tool_reply) = match outcome {
                WaitOutcome::Finished(code) => {
                    let st = match code {
                        Some(0) | None => ToolStepStatus::Completed,
                        Some(_) => ToolStepStatus::Error,
                    };
                    let code_str = code
                        .map(|c| format!("exit_code={c}"))
                        .unwrap_or_else(|| "已完成".to_string());
                    (
                        Some(pane_id),
                        st,
                        format!("分屏 #{} 命令执行结束（{code_str}）：\n{clipped}", pane_id.short()),
                    )
                }
                WaitOutcome::StartupObserved => (
                    None,
                    ToolStepStatus::Completed,
                    format!(
                        "常驻命令已在分屏 #{} 启动并观察未退出（该分屏现保持运行占用状态，后续其他命令请使用其他分屏或 split_pane）。启动输出：\n{clipped}",
                        pane_id.short()
                    ),
                ),
                WaitOutcome::TimedOut => (
                    if last_prompt_ready {
                        Some(pane_id)
                    } else {
                        None
                    },
                    ToolStepStatus::Error,
                    format!(
                        "命令在分屏 #{} 等待超时仍未检测到结束信号（若需要非交互式执行，请优先使用默认 direct 模式）。当前已产生输出：\n{clipped}",
                        pane_id.short()
                    ),
                ),
                WaitOutcome::Interrupted(CommandInterruptKind::SkipWait) => (
                    None,
                    ToolStepStatus::Completed,
                    format!(
                        "已跳过等待（命令仍在分屏 #{} 运行中）。当前输出：\n{clipped}",
                        pane_id.short()
                    ),
                ),
                WaitOutcome::Interrupted(CommandInterruptKind::SendCtrlC) => (
                    Some(pane_id),
                    ToolStepStatus::Rejected,
                    format!(
                        "用户已向分屏 #{} 发送 Ctrl+C 中断该命令。中断前输出：\n{clipped}",
                        pane_id.short()
                    ),
                ),
            };

            let split_inline_after_block = if target.pane_id() == Some(pane_id) {
                post_ws
                    .as_ref()
                    .and_then(|s| s.latest_block_id(pane_id))
                    .filter(|&new_bid| Some(new_bid) != before_latest_block_id)
            } else {
                None
            };

            let _ = tx.send(InternalEvent::SingleToolDone {
                target,
                run_id,
                call_id: cid,
                call_name: cname,
                output: tool_reply,
                status: step_status,
                queue,
                clear_busy_pane: clear_busy,
                split_inline_after_block,
                activated_mcp_tools: Vec::new(),
            });
        });
    }

    pub(super) async fn finish_single_tool_call(
        &mut self,
        target: AgentSessionTarget,
        call_id: &str,
        call_name: &str,
        mut output: String,
        status: ToolStepStatus,
        mut queue: ToolExecutionQueue,
    ) {
        if let Some(sess) = self.sessions.get_mut(&target) {
            if let Some(tr) = sess.current_trace.as_mut() {
                tr.tool_calls_total += 1;
                if status == ToolStepStatus::Error {
                    tr.tool_errors += 1;
                }
            }
            if sess.loop_guard.take_repeat_warning(call_id) {
                output.push_str(
                    "\n\n[系统提示] 你已使用相同参数第 2 次调用该工具，请直接基于现有证据推进修复或回答用户，不要再次重复调用。",
                );
            }
            if sess
                .loop_guard
                .record_outcome(call_id, call_name, status == ToolStepStatus::Error)
            {
                queue.tools_downgraded = true;
                output.push_str(
                    "\n\n[系统熔断] 工具调用连续多次失败，本轮已暂停继续调用工具。请立即根据已收集信息总结根因，并向用户提供清晰、可直接执行的下一步方案。",
                );
            }
            sess.update_tool_step(call_id, status, Some(output.clone()));
            sess.messages
                .push(ChatMessage::tool(call_id, call_name, output));
        }
        self.persist_session(target);
        self.publish_snapshot(target, true, false);
        Box::pin(self.advance_agent_tool_queue(target, queue)).await;
    }

}
