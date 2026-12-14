//! Human-in-the-loop approval & plan-approval resolution state transitions.

use crate::ai::ChatMessage;
use crate::ai_runtime::actor::AgentActor;
use crate::ai_runtime::ports::WorkspaceTerminalState;
use crate::ai_runtime::session::{
    ActiveAgentRun, ActiveRunPhase, AgentDisplayItem, AgentSessionTarget, ApprovalTarget,
    PendingAgentAction, ToolStepStatus, validate_approval_freshness,
};
use crate::ai_runtime::{ActionDecision, RuntimeEvent};
use crate::config::AiAgentMode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

impl AgentActor {
    pub(super) async fn handle_resolve_action(
        &mut self,
        target: AgentSessionTarget,
        decision: ActionDecision,
    ) {
        let pending = self
            .sessions
            .get_mut(&target)
            .and_then(|s| s.pending_action.take());
        let Some(pending) = pending else {
            return;
        };

        match (decision, pending) {
            (
                ActionDecision::Approve,
                PendingAgentAction::Approval {
                    call_id,
                    target: ApprovalTarget::WritePatch { patch, .. },
                    mut queue,
                },
            ) => {
                let front = queue.pending_calls.pop_front();
                queue.auto_steps_used += 1;
                let tool_name = front
                    .as_ref()
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "edit_file".to_string());
                // Mark active synchronously so `wait_idle` tracks the continuation run.
                let run_id = queue.run_id;
                let max_steps = self.max_auto_steps_for_mode(self.effective_agent_mode(target));
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.active_run = Some(ActiveAgentRun {
                        run_id,
                        cancel_flag: Arc::new(AtomicBool::new(false)),
                        phase: ActiveRunPhase::RunningTools {
                            summary: format!("写入 {}", patch.path.display()),
                            step: queue.auto_steps_used,
                            max_steps,
                        },
                    });
                }
                self.apply_write_patch_now(target, &call_id, &tool_name, &patch, queue)
                    .await;
            }

            (
                ActionDecision::Approve,
                PendingAgentAction::Approval {
                    call_id,
                    target: approval_target,
                    mut queue,
                },
            ) => {
                let ws_state = self
                    .ports
                    .terminal
                    .workspace_snapshot(target.ws_id())
                    .unwrap_or_else(|_| WorkspaceTerminalState {
                        ws_id: target.ws_id(),
                        ..Default::default()
                    });
                let busy_panes = self.busy_panes_snapshot();
                if let Err(stale_reason) = validate_approval_freshness(
                    &approval_target,
                    &ws_state.panes,
                    &ws_state.screens,
                    &busy_panes,
                ) {
                    let front = queue.pending_calls.pop_front();
                    queue.auto_steps_used += 1;
                    let tool_name = front
                        .as_ref()
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "tool".to_string());
                    if let Some(sess) = self.sessions.get_mut(&target)
                        && let Some(tr) = sess.current_trace.as_mut()
                    {
                        tr.approval_freshness_rejects += 1;
                    }
                    let _ = self.event_tx.send(RuntimeEvent::Toast {
                        message: stale_reason.clone(),
                    });
                    self.finish_single_tool_call(
                        target,
                        &call_id,
                        &tool_name,
                        stale_reason,
                        ToolStepStatus::Error,
                        queue,
                    )
                    .await;
                    return;
                }

                if let ApprovalTarget::ProcessControl {
                    pane_id,
                    force,
                    block_id,
                    is_restart,
                    ..
                } = approval_target
                {
                    let front = queue.pending_calls.pop_front();
                    queue.auto_steps_used += 1;
                    let tool_name = front.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| {
                        if is_restart {
                            "restart_block".to_string()
                        } else {
                            "stop_process".to_string()
                        }
                    });
                    self.execute_process_control_now(
                        target, &call_id, &tool_name, pane_id, force, block_id, is_restart, queue,
                    )
                    .await;
                    return;
                }

                queue.approved_current = true;
                self.advance_agent_tool_queue(target, queue).await;
            }

            (ActionDecision::Approve, PendingAgentAction::PlanApproval { .. }) => {
                self.set_session_agent_mode(target, AiAgentMode::Execute, false);
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.loop_guard.reset();
                    sess.display_items.push(AgentDisplayItem::SystemNotice {
                        text: "✓ 已批准执行计划，当前会话已自动切换至「⚡ 动手执行」模式开始落地。"
                            .to_string(),
                        is_error: false,
                    });
                    sess.messages.push(ChatMessage::user(
                        "我已审阅并批准上述执行计划。请现在按计划逐步修改文件、运行验证命令并汇报结果。"
                            .to_string(),
                    ));
                }
                self.persist_session(target);
                self.start_agent_llm_step(target, 0, false, None);
            }

            (
                ActionDecision::Reject,
                PendingAgentAction::Approval {
                    call_id,
                    mut queue,
                    ..
                },
            ) => {
                // Host-enforced Reject-Stops-Loop gate.
                if let Some(sess) = self.sessions.get_mut(&target) {
                    if let Some(front) = queue.pending_calls.pop_front() {
                        sess.update_tool_step(
                            &call_id,
                            ToolStepStatus::Rejected,
                            Some("用户已拒绝此操作（本轮已停手）".to_string()),
                        );
                        sess.messages.push(ChatMessage::tool(
                            front.id,
                            front.name,
                            "用户已拒绝此操作。Host 已强制停止本轮全部工具调用，请勿再尝试执行命令或换用其他方式绕过，直接用简明中文告知用户当前状态与手动操作建议。".to_string(),
                        ));
                    }
                    while let Some(rem) = queue.pending_calls.pop_front() {
                        sess.update_tool_step(
                            &rem.id,
                            ToolStepStatus::Rejected,
                            Some("因前序操作被拒绝，已取消本步".to_string()),
                        );
                        sess.messages.push(ChatMessage::tool(
                            rem.id,
                            rem.name,
                            "前序操作已被用户拒绝，Host 已终止本轮全部后续工具调用。".to_string(),
                        ));
                    }
                    sess.display_items.push(AgentDisplayItem::SystemNotice {
                        text: "🛑 你已拒绝当前操作，本轮已立即停止全部工具调用（仅允许文字建议）。"
                            .to_string(),
                        is_error: false,
                    });
                }
                self.persist_session(target);
                self.start_agent_llm_step(target, queue.auto_steps_used, true, None);
            }

            (ActionDecision::Reject, PendingAgentAction::PlanApproval { .. }) => {
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.display_items.push(AgentDisplayItem::SystemNotice {
                        text: "已保留上方计划（未执行改动），你可以继续补充要求或修改方案。"
                            .to_string(),
                        is_error: false,
                    });
                }
                self.persist_session(target);
                self.publish_snapshot(target, true, true);
            }

            (
                ActionDecision::FillToTerminal,
                PendingAgentAction::Approval {
                    call_id,
                    target: ApprovalTarget::RunCommand {
                        pane_id, command, ..
                    },
                    mut queue,
                },
            ) => {
                if let Some(front) = queue.pending_calls.pop_front()
                    && let Some(sess) = self.sessions.get_mut(&target)
                {
                    sess.update_tool_step(
                        &call_id,
                        ToolStepStatus::Rejected,
                        Some("已填入终端交由用户手动编辑".to_string()),
                    );
                    sess.messages.push(ChatMessage::tool(
                        front.id,
                        front.name,
                        "用户选择将该命令填入终端自行编辑执行，智能体无需重复发送此命令。"
                            .to_string(),
                    ));
                    while let Some(rem) = queue.pending_calls.pop_front() {
                        sess.update_tool_step(&rem.id, ToolStepStatus::Rejected, None);
                        sess.messages.push(ChatMessage::tool(
                            rem.id,
                            rem.name,
                            "前序命令已转交用户手动编辑，跳过后续工具调用。".to_string(),
                        ));
                    }
                }
                self.persist_session(target);
                self.publish_snapshot(target, true, true);
                let _ = self.event_tx.send(RuntimeEvent::FillTerminalInput {
                    pane_id,
                    command,
                });
            }

            // Mismatched decision/pending pair: restore pending_action safely (idempotent).
            (_, other_pending) => {
                if let Some(sess) = self.sessions.get_mut(&target) {
                    sess.pending_action = Some(other_pending);
                }
            }
        }
    }

}
