//! Private two-phase tool pipeline (`prepare` -> policy/parallel-batch -> `execute`).
//!
//! Unifies all ~13 built-in tools, `search_symbols`, `search_mcp_tools`, and `mcp__*`
//! behind a single preparation path so serial and parallel read-only dispatch never
//! drift or duplicate argument parsing, path validation, or risk evaluation.

use crate::ai::{RiskLevel, ToolCall, extract_screen_text, truncate_tool_output};
use crate::ai_runtime::ports::WorkspaceTerminalState;
use crate::ai_runtime::session::{
    ApprovalTarget, CommandWaitMode, PaneApprovalSnapshot, ToolStepStatus,
};
use crate::ai_tools::{
    MAX_TOOL_READ_LINES, PathAccess, PreparedFilePatch, check_read_path_access,
    check_write_path_access, detect_pane_busy_reason, evaluate_run_command_risk,
    execute_git_inspect, execute_list_directory, execute_read_file, execute_search_files,
    extract_prompt_cwd_from_screen, format_blocks_list, format_panes_list, prepare_edit_file,
    prepare_write_file, resolve_effective_cwd, resolve_pane_in_workspace,
};
use crate::config::{AiConfig, AiPermissionMode, McpServerConfig};
use crate::mcp_client::{McpToolSpec, search_mcp_tool_specs};
use crate::repo_index::format_symbol_search_results;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use wmux_protocol::layout::SplitAxis;
use wmux_protocol::model::{BlockId, PaneId, ShellProfile};

pub(crate) struct PrepareContext<'a> {
    pub ws_state: &'a WorkspaceTerminalState,
    pub default_pane: Option<PaneId>,
    pub ws_root: Option<&'a Path>,
    pub busy_panes: &'a HashSet<PaneId>,
    pub ai_config: &'a AiConfig,
    pub mcp_tools_cache: &'a [McpToolSpec],
    pub was_approved: bool,
}

#[derive(Debug)]
pub(crate) enum ReadOnlyJob {
    ListDirectory {
        call: ToolCall,
        path: PathBuf,
    },
    ReadFile {
        call: ToolCall,
        path: PathBuf,
        start_line: Option<usize>,
        end_line: Option<usize>,
    },
    SearchFiles {
        call: ToolCall,
        path: PathBuf,
        pattern: String,
    },
    GitInspect {
        call: ToolCall,
        path: PathBuf,
        include_diff: bool,
    },
    SearchSymbols {
        call: ToolCall,
        root_dir: PathBuf,
        query: String,
        limit: usize,
    },
    Instant {
        call: ToolCall,
        output: String,
        status: ToolStepStatus,
        activated_mcp_tools: Vec<String>,
    },
}

impl ReadOnlyJob {
    pub(crate) fn call(&self) -> &ToolCall {
        match self {
            Self::ListDirectory { call, .. }
            | Self::ReadFile { call, .. }
            | Self::SearchFiles { call, .. }
            | Self::GitInspect { call, .. }
            | Self::SearchSymbols { call, .. }
            | Self::Instant { call, .. } => call,
        }
    }

    /// Executes a read-only job (blocking FS/git/index work — caller runs inside `spawn_blocking`).
    pub(crate) fn run_blocking(self) -> (String, String, String, ToolStepStatus, Vec<String>) {
        match self {
            Self::ListDirectory { call, path } => (
                call.id,
                call.name,
                execute_list_directory(&path),
                ToolStepStatus::Completed,
                Vec::new(),
            ),
            Self::ReadFile {
                call,
                path,
                start_line,
                end_line,
            } => (
                call.id,
                call.name,
                execute_read_file(&path, start_line, end_line),
                ToolStepStatus::Completed,
                Vec::new(),
            ),
            Self::SearchFiles {
                call,
                path,
                pattern,
            } => (
                call.id,
                call.name,
                execute_search_files(&path, &pattern),
                ToolStepStatus::Completed,
                Vec::new(),
            ),
            Self::GitInspect {
                call,
                path,
                include_diff,
            } => (
                call.id,
                call.name,
                execute_git_inspect(&path, include_diff),
                ToolStepStatus::Completed,
                Vec::new(),
            ),
            Self::SearchSymbols {
                call,
                root_dir,
                query,
                limit,
            } => (
                call.id,
                call.name,
                format_symbol_search_results(&root_dir, &query, limit),
                ToolStepStatus::Completed,
                Vec::new(),
            ),
            Self::Instant {
                call,
                output,
                status,
                activated_mcp_tools,
            } => (call.id, call.name, output, status, activated_mcp_tools),
        }
    }
}

#[derive(Debug)]
pub(crate) enum PreparedTool {
    /// Safe read-only operation eligible for concurrent batching.
    ReadOnly(ReadOnlyJob),
    /// Pauses the turn to request explicit user approval before executing.
    RequiresApproval {
        call: ToolCall,
        target: ApprovalTarget,
    },
    /// Ready-to-apply file patch (`edit_file` / `write_file`).
    WritePatch {
        call: ToolCall,
        patch: PreparedFilePatch,
    },
    /// Ready-to-execute process control (`stop_process` / `restart_block`).
    ProcessControl {
        call: ToolCall,
        pane_id: PaneId,
        force: bool,
        block_id: Option<BlockId>,
        is_restart: bool,
    },
    /// Daemon RPC: capture pane scrollback/screen.
    CapturePane {
        call: ToolCall,
        pane_id: PaneId,
        lines: usize,
        fallback_text: String,
    },
    /// Daemon RPC: split pane.
    SplitPane {
        call: ToolCall,
        base_pane_id: PaneId,
        axis: SplitAxis,
        cwd: Option<String>,
    },
    /// Headless direct shell command execution.
    RunDirectCommand {
        call: ToolCall,
        pane_id: PaneId,
        command: String,
        cwd: Option<PathBuf>,
        shell: Option<ShellProfile>,
    },
    /// Interactive pane command execution + event-driven wait.
    RunPaneCommand {
        call: ToolCall,
        pane_id: PaneId,
        command: String,
        wait_mode: CommandWaitMode,
        shell_id: String,
    },
    /// External MCP tool invocation.
    McpCall {
        call: ToolCall,
        server: McpServerConfig,
        tool_name: String,
        args: serde_json::Value,
    },
    /// Immediate validation/policy error or no-op completion.
    Immediate {
        call: ToolCall,
        output: String,
        status: ToolStepStatus,
    },
}

/// Resolves the freshest effective working directory for `pane_id` inside `ws_state`.
pub(crate) fn resolve_pane_effective_cwd(
    ws_state: &WorkspaceTerminalState,
    pane_id: Option<PaneId>,
) -> Option<PathBuf> {
    let pane_info = pane_id.and_then(|pid| ws_state.pane(pid));
    let pane_cwd = pane_info.and_then(|p| p.cwd.as_deref());
    let active_block = pane_id.and_then(|pid| ws_state.active_block_for(pid));
    let has_running = active_block.is_some();

    if !has_running
        && let Some(live_prompt_cwd) = pane_id
            .and_then(|pid| ws_state.screens.get(&pid))
            .and_then(|scr| extract_prompt_cwd_from_screen(scr))
    {
        return Some(PathBuf::from(live_prompt_cwd));
    }

    let active_block_cwd = active_block.and_then(|b| b.cwd.as_deref());
    let latest_block_cwd = pane_id
        .and_then(|pid| ws_state.blocks_for(pid).last())
        .and_then(|b| b.summary.cwd.as_deref());
    let ws_cwd = ws_state.workspace_cwd.as_deref();

    resolve_effective_cwd(pane_cwd, active_block_cwd, latest_block_cwd, ws_cwd).or_else(|| {
        pane_id
            .and_then(|pid| ws_state.screens.get(&pid))
            .and_then(|scr| extract_prompt_cwd_from_screen(scr))
            .map(PathBuf::from)
    })
}

/// Phase 1: Pure preparation (argument parsing, path access check, diff preparation, risk & approval gating).
/// Performs ZERO side effects (except read-only disk reads when preparing file diffs).
pub(crate) fn prepare_tool_call(call: ToolCall, ctx: &PrepareContext<'_>) -> PreparedTool {
    let args: serde_json::Value =
        serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({}));
    let full_auto = ctx.ai_config.is_full_auto();
    let ws_panes = &ctx.ws_state.panes;

    match call.name.as_str() {
        "list_directory" | "read_file" | "search_files" | "git_inspect" => {
            let raw_path = match call.name.as_str() {
                "git_inspect" => ctx
                    .ws_root
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| ".".to_string()),
                _ => args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string)
                    .or_else(|| ctx.ws_root.map(|p| p.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| ".".to_string()),
            };
            let check_sensitive = call.name == "read_file";
            let resolved_path = match check_read_path_access(&raw_path, ctx.ws_root, check_sensitive)
            {
                PathAccess::Allowed(p) => p,
                PathAccess::RequiresApproval {
                    resolved_path,
                    reason,
                    risk,
                } if !ctx.was_approved && !full_auto => {
                    return PreparedTool::RequiresApproval {
                        call,
                        target: ApprovalTarget::ReadPath {
                            resolved_path,
                            reason,
                            risk,
                        },
                    };
                }
                PathAccess::RequiresApproval { resolved_path, .. } => resolved_path,
            };

            let job = match call.name.as_str() {
                "list_directory" => ReadOnlyJob::ListDirectory {
                    call,
                    path: resolved_path,
                },
                "read_file" => ReadOnlyJob::ReadFile {
                    call,
                    path: resolved_path,
                    start_line: args
                        .get("start_line")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    end_line: args
                        .get("end_line")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                },
                "search_files" => ReadOnlyJob::SearchFiles {
                    call,
                    path: resolved_path,
                    pattern: args
                        .get("pattern")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                },
                _ => ReadOnlyJob::GitInspect {
                    call,
                    path: resolved_path,
                    include_diff: args
                        .get("include_diff")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                },
            };
            PreparedTool::ReadOnly(job)
        }

        "search_symbols" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(20);
            let Some(root_dir) = ctx.ws_root.map(Path::to_path_buf) else {
                return PreparedTool::Immediate {
                    call,
                    output: "未识别当前工作区目录，无法执行符号索引检索。".to_string(),
                    status: ToolStepStatus::Error,
                };
            };
            PreparedTool::ReadOnly(ReadOnlyJob::SearchSymbols {
                call,
                root_dir,
                query,
                limit,
            })
        }

        "search_mcp_tools" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| (n as usize).clamp(1, 12))
                .unwrap_or(6);
            let matched = search_mcp_tool_specs(ctx.mcp_tools_cache, query, limit);
            if matched.is_empty() {
                PreparedTool::ReadOnly(ReadOnlyJob::Instant {
                    call,
                    output: format!(
                        "在 {} 个已连接 MCP 工具中未找到匹配 `{query}` 的工具。",
                        ctx.mcp_tools_cache.len()
                    ),
                    status: ToolStepStatus::Completed,
                    activated_mcp_tools: Vec::new(),
                })
            } else {
                let mut lines = vec![format!(
                    "已按需装载 {} 个 MCP 工具（可直接调用）：",
                    matched.len()
                )];
                let mut activated = Vec::with_capacity(matched.len());
                for spec in matched {
                    activated.push(spec.namespaced_name.clone());
                    lines.push(format!(
                        "- `{}` ({} / {}): {}",
                        spec.namespaced_name, spec.server_name, spec.tool_name, spec.description
                    ));
                }
                PreparedTool::ReadOnly(ReadOnlyJob::Instant {
                    call,
                    output: lines.join("\n"),
                    status: ToolStepStatus::Completed,
                    activated_mcp_tools: activated,
                })
            }
        }

        "list_panes" => PreparedTool::ReadOnly(ReadOnlyJob::Instant {
            call,
            output: format_panes_list(ws_panes, ctx.default_pane),
            status: ToolStepStatus::Completed,
            activated_mcp_tools: Vec::new(),
        }),

        "list_blocks" => {
            let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
            let requested_bid = args.get("block_id").and_then(|v| v.as_u64());
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(10);
            match resolve_pane_in_workspace(raw_pid, ctx.default_pane, ws_panes) {
                Ok(target_pid) => {
                    let blocks_ref = ctx.ws_state.blocks_for(target_pid);
                    let active_opt = ctx.ws_state.active_block_for(target_pid);
                    PreparedTool::ReadOnly(ReadOnlyJob::Instant {
                        call,
                        output: format_blocks_list(
                            target_pid,
                            blocks_ref,
                            active_opt,
                            requested_bid,
                            limit,
                        ),
                        status: ToolStepStatus::Completed,
                        activated_mcp_tools: Vec::new(),
                    })
                }
                Err(err) => PreparedTool::ReadOnly(ReadOnlyJob::Instant {
                    call,
                    output: format!("{err:#}"),
                    status: ToolStepStatus::Error,
                    activated_mcp_tools: Vec::new(),
                }),
            }
        }

        "stop_process" | "restart_block" => {
            let is_restart = call.name == "restart_block";
            let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let block_id = args.get("block_id").and_then(|v| v.as_u64()).map(BlockId);
            let target_pid = match resolve_pane_in_workspace(raw_pid, ctx.default_pane, ws_panes) {
                Ok(pid) => pid,
                Err(err) => {
                    return PreparedTool::Immediate {
                        call,
                        output: format!("{err:#}"),
                        status: ToolStepStatus::Error,
                    };
                }
            };
            let target_pane = ctx.ws_state.pane(target_pid);
            let active_blk = ctx.ws_state.active_block_for(target_pid).cloned();
            if !is_restart && active_blk.is_none() {
                return PreparedTool::Immediate {
                    call,
                    output: format!(
                        "分屏 #{} 当前没有运行中的前台进程块，无需停止。",
                        target_pid.short()
                    ),
                    status: ToolStepStatus::Completed,
                };
            }
            if ctx.was_approved || full_auto {
                return PreparedTool::ProcessControl {
                    call,
                    pane_id: target_pid,
                    force,
                    block_id,
                    is_restart,
                };
            }
            let pane_label = format!(
                "#{} ({})",
                target_pid.short(),
                target_pane.map(|p| p.shell.name.as_str()).unwrap_or("Shell")
            );
            let action_label = if is_restart {
                "请求重启/重跑进程块".to_string()
            } else if force {
                "请求强杀子进程树（保留 Shell）".to_string()
            } else {
                "请求停止运行中进程 (Ctrl+C)".to_string()
            };
            let command_preview = active_blk
                .as_ref()
                .map(|b| b.command.clone())
                .or_else(|| {
                    block_id.and_then(|bid| {
                        ctx.ws_state
                            .blocks_for(target_pid)
                            .iter()
                            .find(|b| b.summary.id == bid)
                            .map(|b| b.summary.command.clone())
                    })
                })
                .unwrap_or_else(|| "(当前/最近命令块)".to_string());
            let risk = if !is_restart && force {
                RiskLevel::Destructive
            } else {
                RiskLevel::Caution
            };
            let snapshot = PaneApprovalSnapshot {
                pane_id: target_pid,
                expected_cwd: target_pane.and_then(|p| p.cwd.clone()),
                expected_active_block_id: active_blk.as_ref().map(|b| b.id),
                require_idle: false,
            };
            PreparedTool::RequiresApproval {
                call,
                target: ApprovalTarget::ProcessControl {
                    pane_id: target_pid,
                    pane_label,
                    action_label,
                    command_preview,
                    force,
                    block_id,
                    is_restart,
                    snapshot,
                    risk,
                },
            }
        }

        "edit_file" | "write_file" => {
            let raw_path = args
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim();
            let (resolved_path, risk, warning) = check_write_path_access(raw_path, ctx.ws_root);

            let patch_res = if call.name == "edit_file" {
                let old_text = args
                    .get("old_text")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let new_text = args
                    .get("new_text")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                prepare_edit_file(&resolved_path, old_text, new_text)
            } else {
                let content = args
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let create_only = args
                    .get("create_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                prepare_write_file(&resolved_path, content, create_only)
            };

            let patch = match patch_res {
                Ok(p) => p,
                Err(err) => {
                    return PreparedTool::Immediate {
                        call,
                        output: format!("无法准备文件写入补丁：{err:#}"),
                        status: ToolStepStatus::Error,
                    };
                }
            };

            if ctx.was_approved || (full_auto && risk != RiskLevel::Destructive) {
                PreparedTool::WritePatch { call, patch }
            } else {
                PreparedTool::RequiresApproval {
                    call,
                    target: ApprovalTarget::WritePatch {
                        patch: Box::new(patch),
                        warning,
                        risk,
                    },
                }
            }
        }

        "capture_pane" => {
            let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
            let lines = args
                .get("lines")
                .and_then(|v| v.as_u64())
                .map(|n| (n as usize).clamp(10, MAX_TOOL_READ_LINES))
                .unwrap_or(80);
            let target_pid = match resolve_pane_in_workspace(raw_pid, ctx.default_pane, ws_panes) {
                Ok(pid) => pid,
                Err(err) => {
                    return PreparedTool::Immediate {
                        call,
                        output: format!("{err:#}"),
                        status: ToolStepStatus::Error,
                    };
                }
            };
            let fallback_text = ctx
                .ws_state
                .screens
                .get(&target_pid)
                .map(|s| extract_screen_text(&s.rows_data, lines))
                .unwrap_or_default();
            PreparedTool::CapturePane {
                call,
                pane_id: target_pid,
                lines,
                fallback_text,
            }
        }

        "split_pane" => {
            let raw_pid = args.get("pane_id").and_then(|v| v.as_str());
            let base_pane_id = match resolve_pane_in_workspace(raw_pid, ctx.default_pane, ws_panes)
            {
                Ok(pid) => pid,
                Err(err) => {
                    return PreparedTool::Immediate {
                        call,
                        output: format!("{err:#}"),
                        status: ToolStepStatus::Error,
                    };
                }
            };
            let axis = match args.get("direction").and_then(|v| v.as_str()) {
                Some(d) if d.eq_ignore_ascii_case("down") => SplitAxis::Vertical,
                _ => SplitAxis::Horizontal,
            };
            let cwd = args
                .get("cwd")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string);
            PreparedTool::SplitPane {
                call,
                base_pane_id,
                axis,
                cwd,
            }
        }

        "run_command" => {
            let command = args
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            if command.is_empty() {
                return PreparedTool::Immediate {
                    call,
                    output: "错误：run_command 的 command 参数不能为空".to_string(),
                    status: ToolStepStatus::Error,
                };
            }
            let raw_wait_mode = args
                .get("wait_mode")
                .and_then(|v| v.as_str())
                .unwrap_or("completion");
            let wait_mode = CommandWaitMode::from_arg(Some(raw_wait_mode));
            let raw_target_mode = args
                .get("target_mode")
                .and_then(|v| v.as_str())
                .map(str::trim);
            let raw_pid = args
                .get("pane_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let use_direct = wait_mode == CommandWaitMode::Completion
                && match raw_target_mode {
                    Some(m) if m.eq_ignore_ascii_case("direct") => true,
                    Some(m) if m.eq_ignore_ascii_case("pane") => false,
                    _ => raw_pid.is_none(),
                };

            let target_pid = match resolve_pane_in_workspace(raw_pid, ctx.default_pane, ws_panes) {
                Ok(pid) => pid,
                Err(err) => {
                    return PreparedTool::Immediate {
                        call,
                        output: format!("{err:#}"),
                        status: ToolStepStatus::Error,
                    };
                }
            };
            let target_pane_info = ctx.ws_state.pane(target_pid).cloned();

            if !use_direct && let Some(pane_info) = target_pane_info.as_ref() {
                let screen = ctx.ws_state.screens.get(&target_pid).map(|s| s.as_ref());
                let busy_tracked = ctx.busy_panes.contains(&target_pid);
                if let Some(busy_reason) = detect_pane_busy_reason(pane_info, screen, busy_tracked)
                {
                    return PreparedTool::Immediate {
                        call,
                        output: format!(
                            "拒绝执行：{busy_reason}。请改用 `target_mode: \"direct\"` 直接无头执行，或先调用 `split_pane` 新建空闲分屏后再执行该命令。"
                        ),
                        status: ToolStepStatus::Error,
                    };
                }
            }

            let risk = evaluate_run_command_risk(&command, raw_wait_mode);
            let perm = ctx.ai_config.effective_permission_mode();
            let needs_approval = !ctx.was_approved
                && match perm {
                    AiPermissionMode::FullAuto => risk == RiskLevel::Destructive,
                    AiPermissionMode::AutoSafe => risk != RiskLevel::Safe,
                    AiPermissionMode::Manual => true,
                };

            let exec_cwd = resolve_pane_effective_cwd(ctx.ws_state, Some(target_pid))
                .or_else(|| ctx.ws_root.map(Path::to_path_buf));

            if needs_approval {
                let shell_label = target_pane_info
                    .as_ref()
                    .map(|p| p.shell.name.as_str())
                    .unwrap_or("PowerShell");
                let cwd_suffix = exec_cwd
                    .as_ref()
                    .map(|p| format!(" · {}", p.display()))
                    .unwrap_or_default();
                let pane_label = if use_direct {
                    format!("直接执行 ({shell_label}{cwd_suffix})")
                } else {
                    format!("#{} ({shell_label}{cwd_suffix})", target_pid.short())
                };
                return PreparedTool::RequiresApproval {
                    call,
                    target: ApprovalTarget::RunCommand {
                        pane_id: target_pid,
                        pane_label,
                        command,
                        wait_mode,
                        risk,
                        snapshot: Some(PaneApprovalSnapshot {
                            pane_id: target_pid,
                            expected_cwd: target_pane_info.as_ref().and_then(|p| p.cwd.clone()),
                            expected_active_block_id: target_pane_info
                                .as_ref()
                                .and_then(|p| p.active_block.as_ref().map(|b| b.id)),
                            require_idle: !use_direct,
                        }),
                    },
                };
            }

            if use_direct {
                PreparedTool::RunDirectCommand {
                    call,
                    pane_id: target_pid,
                    command,
                    cwd: exec_cwd,
                    shell: target_pane_info.map(|p| p.shell),
                }
            } else {
                let shell_id = target_pane_info
                    .map(|p| p.shell.id)
                    .unwrap_or_default();
                PreparedTool::RunPaneCommand {
                    call,
                    pane_id: target_pid,
                    command,
                    wait_mode,
                    shell_id,
                }
            }
        }

        other if other.starts_with("mcp__") => {
            let Some(spec) = ctx
                .mcp_tools_cache
                .iter()
                .find(|s| s.namespaced_name == other)
                .cloned()
            else {
                let output = format!("未找到 MCP 工具 `{other}`，请检查 [[ai.mcp_servers]] 配置");
                return PreparedTool::Immediate {
                    call,
                    output,
                    status: ToolStepStatus::Error,
                };
            };
            let Some(srv_cfg) = ctx
                .ai_config
                .mcp_servers
                .iter()
                .find(|s| s.enabled && s.name == spec.server_name)
                .cloned()
            else {
                return PreparedTool::Immediate {
                    call,
                    output: format!("MCP 服务 `{}` 未启用或不存在", spec.server_name),
                    status: ToolStepStatus::Error,
                };
            };

            if !ctx.was_approved && !full_auto {
                let args_pretty =
                    serde_json::to_string_pretty(&args).unwrap_or_else(|_| call.arguments.clone());
                return PreparedTool::RequiresApproval {
                    call,
                    target: ApprovalTarget::McpTool {
                        server_name: spec.server_name,
                        tool_name: spec.tool_name,
                        arguments_pretty: args_pretty,
                        risk: RiskLevel::Caution,
                    },
                };
            }

            PreparedTool::McpCall {
                call,
                server: srv_cfg,
                tool_name: spec.tool_name,
                args,
            }
        }

        other => PreparedTool::Immediate {
            call: call.clone(),
            output: format!("未知工具 `{other}`"),
            status: ToolStepStatus::Error,
        },
    }
}

pub(crate) fn summarize_tool_call(tc: &ToolCall) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&tc.arguments) else {
        return String::new();
    };
    let raw = match tc.name.as_str() {
        "run_command" => val.get("command").and_then(|v| v.as_str()).unwrap_or(""),
        "read_file" | "list_directory" | "edit_file" | "write_file" => {
            val.get("path").and_then(|v| v.as_str()).unwrap_or(".")
        }
        "search_files" => val.get("pattern").and_then(|v| v.as_str()).unwrap_or(""),
        "search_symbols" | "search_mcp_tools" => {
            val.get("query").and_then(|v| v.as_str()).unwrap_or("")
        }
        "split_pane" => val.get("direction").and_then(|v| v.as_str()).unwrap_or("right"),
        "capture_pane" | "list_blocks" | "stop_process" | "restart_block" => val
            .get("pane_id")
            .and_then(|v| v.as_str())
            .unwrap_or("当前分屏"),
        _ => "",
    };
    let clipped: String = raw.chars().take(80).collect();
    if raw.chars().count() > 80 {
        format!("{clipped}…")
    } else {
        clipped
    }
}

pub(crate) fn extract_reasoning_preview_line(reasoning: &str, max_chars: usize) -> Option<String> {
    let last_line = reasoning
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let clipped: String = last_line.chars().take(max_chars).collect();
    if last_line.chars().count() > max_chars {
        Some(format!("{clipped}…"))
    } else {
        Some(clipped)
    }
}

pub(crate) fn format_context_attachments_blocking(
    ws_state: &WorkspaceTerminalState,
    pane_id: PaneId,
    attachments: &[crate::ai_runtime::session::ContextAttachment],
) -> Option<String> {
    use crate::ai_runtime::session::ContextAttachment;
    if attachments.is_empty() {
        return None;
    }
    let mut sections = Vec::new();
    let cwd = resolve_pane_effective_cwd(ws_state, Some(pane_id));
    for att in attachments {
        match att {
            ContextAttachment::Block { block_id, .. } => {
                if let Some(blk) = ws_state
                    .blocks_for(pane_id)
                    .iter()
                    .find(|b| b.summary.id == *block_id)
                {
                    let state = match blk.summary.state {
                        wmux_protocol::model::BlockState::Completed { exit_code: Some(c) } => {
                            format!("退出码 {c}")
                        }
                        wmux_protocol::model::BlockState::Completed { exit_code: None } => {
                            "已完成".to_string()
                        }
                        wmux_protocol::model::BlockState::Running => "运行中".to_string(),
                        wmux_protocol::model::BlockState::Cancelled => "已中断".to_string(),
                    };
                    let plain: String = blk
                        .lines
                        .iter()
                        .map(|l| l.plain_text())
                        .collect::<Vec<_>>()
                        .join("\n");
                    sections.push(format!(
                        "【引用命令块 #{block_id} · `{}` ({state})】\n```\n{}\n```",
                        blk.summary.command,
                        truncate_tool_output(&plain, 80, 4096)
                    ));
                }
            }
            ContextAttachment::File { path, line_range } => {
                let (start, end) = match line_range {
                    Some((s, e)) => (Some(*s), Some(*e)),
                    None => (Some(1), Some(160)),
                };
                let body = execute_read_file(path, start, end);
                sections.push(format!(
                    "【引用文件 `{}`】\n{}",
                    path.display(),
                    truncate_tool_output(&body, 160, 6144)
                ));
            }
            ContextAttachment::GitDiff { staged: _ } => {
                if let Some(root) = cwd.as_deref() {
                    let out = execute_git_inspect(root, true);
                    sections.push(format!(
                        "【引用 Git 状态与 Diff】\n{}",
                        truncate_tool_output(&out, 100, 4096)
                    ));
                }
            }
            ContextAttachment::PaneOutput {
                pane_id: ref_pid,
                label,
            } => {
                if let Some(scr) = ws_state.screens.get(ref_pid) {
                    let txt = extract_screen_text(&scr.rows_data, 50);
                    sections.push(format!(
                        "【引用分屏 #{} ({label})】\n```\n{}\n```",
                        ref_pid.short(),
                        truncate_tool_output(&txt, 50, 3072)
                    ));
                }
            }
        }
    }
    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}
