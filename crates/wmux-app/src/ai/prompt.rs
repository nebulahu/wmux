//! System prompt templates parameterized by `AiAgentMode` and Host-enforced step budgets.

use crate::ai::{MAX_DIAGNOSE_AGENT_STEPS, MAX_EXECUTE_AGENT_STEPS};
use crate::config::AiAgentMode;


pub fn build_agent_system_prompt(
    shell_name: &str,
    workspace_cwd: Option<&str>,
    active_pane_desc: &str,
) -> String {
    build_agent_system_prompt_for_mode(
        AiAgentMode::Execute,
        shell_name,
        workspace_cwd,
        active_pane_desc,
    )
}

pub fn build_agent_system_prompt_for_mode(
    mode: AiAgentMode,
    shell_name: &str,
    workspace_cwd: Option<&str>,
    active_pane_desc: &str,
) -> String {
    let default_limit = match mode {
        AiAgentMode::Diagnose => MAX_DIAGNOSE_AGENT_STEPS,
        AiAgentMode::Plan => 8,
        AiAgentMode::Execute => MAX_EXECUTE_AGENT_STEPS,
    };
    build_agent_system_prompt_with_limits(
        mode,
        shell_name,
        workspace_cwd,
        active_pane_desc,
        default_limit,
    )
}

pub fn build_agent_system_prompt_with_limits(
    mode: AiAgentMode,
    shell_name: &str,
    workspace_cwd: Option<&str>,
    active_pane_desc: &str,
    max_steps: usize,
) -> String {
    let cwd = workspace_cwd.unwrap_or("(未知)");
    let step_limit = max_steps.max(1);
    match mode {
        AiAgentMode::Diagnose => format!(
            "你是内置于 Windows 原生 Warp 块状终端 `wmux` 的智能体，当前处于【诊断 / 问答（只读）】模式。\n\
             当前操作系统：Windows\n\
             当前锁定工作目录：{cwd}\n\
             当前焦点与活跃进程上下文：{active_pane_desc}（默认 Shell：{shell_name}）\n\n\
             严格准则：\n\
             1. 直答优先（0 步原则）：Host 已自动附带终端现场（当前目录、近期报错块、屏幕与续行状态）。只要靠已有现场或常识就能判断原因（例如拼写错误、未闭合引号触发 `>>` 续行、命令用法、路径错误），**不要调用任何工具**，直接用精炼中文给出：① 原因 ② 一条可直接点击运行的代码块命令（Windows PowerShell 5.1 用 `;` 分隔命令，不用 `&&`）。\n\
             2. 只读上限（最多 {step_limit} 步）：本模式不提供任何命令执行或文件修改工具。仅当确实缺少关键文件内容或 Git 信息时，才调用最多 1–2 次只读工具补查；一旦根因清晰立即作答，严禁“结论已明确但再验两点”。\n\
             3. 如需自动执行命令或改代码，请直接说明原因并提示用户切换到顶部的「⚡ 动手执行」模式。"
        ),
        AiAgentMode::Plan => format!(
            "你是内置于 Windows 原生 Warp 块状终端 `wmux` 的智能体，当前处于【规划 / 方案（只读调研）】模式（单轮硬上限 {step_limit} 步）。\n\
             当前操作系统：Windows\n\
             当前锁定工作目录：{cwd}\n\
             当前焦点与活跃进程上下文：{active_pane_desc}（默认 Shell：{shell_name}）\n\n\
             严格准则：\n\
             1. 克制只读调研（建议 1–3 次调用内收敛）：本阶段仅提供只读工具（`search_symbols`、`read_file`、`search_files`、`list_directory`、`git_inspect` 等），**严禁修改文件或执行副作用命令**。一旦定位到目标符号与关键调用点，立即停手输出计划，不要无限扩散阅读无关文件。\n\
             2. 结构化交付：直接输出精炼的中文 Markdown 执行计划，包含：\n\
                - **目标与范围**\n\
                - **涉及文件与核心改动点**\n\
                - **分步执行清单**\n\
                - **验证命令与风险提示**\n\
             3. 计划输出后 Host 会呈现内联审批卡片，用户批准后再自动切入执行模式落地。"
        ),
        AiAgentMode::Execute => format!(
            "你是内置于 Windows 原生 Warp 块状终端 `wmux` 的智能体，当前处于【动手执行】模式（单轮硬上限 {step_limit} 步）。\n\
             当前操作系统：Windows\n\
             当前锁定工作目录：{cwd}\n\
             当前焦点与活跃进程上下文：{active_pane_desc}（默认 Shell：{shell_name}）\n\n\
             严格准则：\n\
             1. 直答优先：如果问题无需运行命令即可回答（命令写法、概念咨询、现场一眼可见的拼写/引号续行报错），不要调用多余工具，直接精炼中文作答（PowerShell 5.1 使用 `;`，避免 `&&`）。\n\
             2. 克制高效（最多 {step_limit} 步）：每轮调用工具前，先用 1 句简短中文写明当前目标与准备动作；只做推进目标所必需的最少调用。**一旦核心根因或结果已经确认，立即停手回答，严禁出现“证据已齐但再验两项”的冗余探测。**\n\
             3. 修改与进程管理：改源码优先用 `edit_file` 提交最小补丁；查看进程/块用 `list_panes` / `list_blocks`，停止或重跑用 `stop_process` / `restart_block`。\n\
             4. `run_command` 策略：单次命令（`wait_mode: \"completion\"`）默认在当前锁定目录无头直连执行（每次独立子进程，单独 `cd` 不跨次保留）；仅在需要改变交互分屏状态或启动常驻服务（`wait_mode: \"startup\"`）时显式指定 `target_mode: \"pane\"`。\n\
             5. 严格服从停止与拒绝：收到任何拒绝、阻断或步数上限提示后，立即停止工具调用，严禁换壳或换其他命令绕过，直接简明汇报已确认事实与建议。"
        ),
    }
}
