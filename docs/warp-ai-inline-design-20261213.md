# `wmux` Route B：Warp 2.0 级画布内联 AI（ADE）架构设计与落地计划

> **基线版本**：`wmux v0.8.0`（Rust + GPUI + ConPTY，已有 `OSC 133` Block 卡片流、`WarpInputEditor`、多协议 ReAct Agent、14 个内置工具 + Diff 审批、Stdio MCP、Worktree 与 Mission Control）  
> **目标形态**：将 `wmux` 从「终端 + 右侧 AI 侧边栏」演进为 **Warp 2.0 级 Agentic Development Environment（ADE）**——人类命令、Shell 输出、AI 思考/计划/工具调用/Diff 审批在同一条 `Block` 时间线内原生交错，底部 `WarpInput` 升级为统一智能输入台，并支持多 Pane 并行多 Agent。

---

## 一、核心架构原则与关键取舍

### 1. 保持 Daemon 边界纯净（零协议破坏）
- **`wmux-daemon` 继续只做终端事实源**：维护 PTY、`OSC 133`、`CommandBlock` 与进程探测，**不把 AI 状态塞进守护进程或升级 IPC 协议**。
- **混合时间线放在客户端 `wmux-app`**：在 `PaneBlockUiState` 中维护客户端逻辑时间线，将 Daemon 推送的 `CommandBlock` 与客户端驱动的 `InlineAgentBlock` 按单调序号/锚点自然交错。
- **零外部 DLL 门禁不破**：本地代码索引、BM25 工具发现等全部纯 Rust 实现，守住单文件 `wmux.exe` 静态链接门禁。

### 2. 从「Workspace 单 Agent」升级为「Pane 级多 Agent 并行」
- 现有 `WorkspaceAgentSession` 按 `WorkspaceId` 索引，一个工作区同时只能跑一个 Agent。
- 升级为 **Pane 级会话绑定（`HashMap<PaneId, PaneAgentSession>`）**：同一个工作区的左右分屏可以**并行跑 2 个独立 Agent**（例如左侧修后端、右侧改前端），并原生汇入顶部 **Mission Control（`Ctrl+Shift+M`）** 的待审批 / 运行中 / 报错态势看板。
- 已有右侧 AI 侧边栏（`Ctrl+Shift+I`）不粗暴删除，而是**默认收起并演进为「变更审查 / 会话历史抽屉」**（集中查看多文件 Diff、Undo 撤回栈、旧版 Workspace 历史会话迁移与跨 Pane 汇总）。

### 3. 完整保留原生终端零退化
- 切到 `PaneViewMode::Classic`、运行 `vim`/`htop`（`ALT_SCREEN`）或开启「原始 PTY」时，行为与当前 v0.8.0 100% 一致，内联 AI 块静默驻留，切回 `Blocks` 视图立即无缝恢复。

---

## 二、总体架构图

```mermaid
flowchart TB
    subgraph Input["底部统一输入台 (warp_input.rs)"]
        UI_MODE["模式切换: Auto / Shell / Agent (Ctrl+I)"]
        CAPS["@ 上下文胶囊 (@file / @block / @git / @pane)"]
        SLASH["/ 斜杠命令 (/plan /clear /rules /workflow)"]
        GHOST["Active AI 幽灵补全 (Ghost Text)"]
        CLS["意图分类器 (classify_agent_input + NL2Cmd)"]
    end

    subgraph Timeline["Pane 统一混合时间线 (block_state.rs + block_view.rs)"]
        TL["TimelineItem 虚拟滚动流 (统一高度测量 & Sticky Header)"]
        TB["TerminalBlock (来自 wmux-daemon OSC 133)"]
        AB["InlineAgentBlock (思考 / 工具步 / Plan 卡 / Diff 审批卡)"]
        RB["RunningBlock (实时 PTY 活区，供人或 Agent 共用)"]
    end

    subgraph Engine["客户端 Agent 编排与知识层 (ai.rs / ai_runner.rs / repo_index.rs)"]
        ROUTER["分级模型路由 (fast / plan / execute Profile)"]
        PLAN["Plan Mode 状态机 (只读调研 → 可编辑计划卡 → 批准执行)"]
        RULES["Rules & Workflows 加载器 (AGENTS.md / .wmux/rules / .wmux.toml)"]
        INDEX["Worktree 感知本地文件与符号索引 (repo_index.rs)"]
        MCP["MCP 动态发现 (≤15 直注 / >15 走 search_mcp_tools)"]
    end

    Input -->|"Shell 命令 / NL2Cmd 回填"| RB
    Input -->|"自然语言 / Agent 模式"| Engine
    Engine -->|"流式更新 / 审批卡 / Plan 卡"| AB
    Engine -->|"run_command 注入当前 Pane PTY"| RB
    RB -->|"OSC 133;D 归档"| TB
    TB -->|"一键 Attach / @block 引用"| CAPS
    TB -->|"完成事件触发异步预测"| GHOST
    TL --- TB
    TL --- AB
    TL --- RB
```

---

## 三、核心模块详细设计

### 3.1 统一混合时间线（`block_state.rs` & `block_view.rs`）

1. **统一键与时间线节点**（`crates/wmux-app/src/ui/block_state.rs`）：
   ```rust
   #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
   pub enum TimelineKey {
       Terminal(BlockId),
       AgentTurn(u64), // Pane 内单调递增 turn_id
   }

   #[derive(Debug, Clone)]
   pub struct InlineAgentTurn {
       pub turn_id: u64,
       pub after_terminal_block: Option<BlockId>, // 锚定位置，确保与 Daemon Block 重建时顺序稳定
       pub started_at_ms: u64,
       pub user_prompt: String,
       pub attachments: Vec<ContextAttachment>,   // 本轮挂载的 @file / @block 胶囊
       pub mode: AiAgentMode,                     // Diagnose / Plan / Execute
       pub items: Vec<AgentDisplayItem>,          // 复用已有渲染项 + 新增 PlanCard / DiffCard
       pub linked_command_blocks: Vec<BlockId>,   // 本轮 Agent 通过 run_command 触发的终端块
       pub collapsed: bool,
   }
   ```
2. **高度测量与虚拟滚动复用**：
   - 将 `PaneBlockUiState::measured_heights` 从 `HashMap<BlockId, f32>` 泛化为 `HashMap<TimelineKey, f32>`；
   - `selected_block` / `pending_scroll_to_block` 同步升级为 `Option<TimelineKey>`，使 `Ctrl+↑/↓` 键盘跨块导航、Sticky Header 吸顶、`BoundsObserverElement::auto_height` 与 `pinned_to_bottom` 自动滚底**同时无缝支持终端块和 AI 块**。
3. **内联审批与交互卡片**（复用 `ai_panel.rs` 已有组件，抽离为共享渲染函数）：
   - 当当前 Pane 的 `PaneAgentSession` 处于 `PendingAgentAction::Approval`（命令审批 / Diff 审批 / 进程操控审批）或 `PlanReview`（计划审批）时，**直接内联渲染在当前活跃 `InlineAgentTurn` 卡片底部**；
   - 审批交互支持键盘快捷键（如卡片聚焦时 `Enter` 批准、`Esc` 拒绝）与鼠标点击，彻底消除“眼睛在终端和右侧栏来回横跳”的割裂感。

---

### 3.2 Universal Input 统一输入台（`warp_input.rs` & `input_router.rs`）

1. **输入模式与实时视觉反馈**：
   ```rust
   #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
   pub enum WarpInputMode {
       #[default]
       Auto,   // 默认：用 classify_agent_input 实时预判并展示预测徽标
       Shell,  // 强制 Shell 命令
       Agent,  // 强制 Agent 对话（含多行自然语言）
   }
   ```
   - **快捷键**：`Ctrl+I` 循环/切换 `Shell ↔ Agent`；在 `Auto` 模式下输入中文、问句、`# ` 或非 Shell 命令文本时，输入卡边框与左侧徽标实时变为「✦ Agent」（或 `# ` 触发的「⌘ 命令生成」），按 `Shift+Tab` 可临时覆盖本条为纯 Shell。
   - **NL2Cmd 轻量命令生成（`# <意图>`）**：调用 `fast_profile` 仅生成单条适配当前 Shell（PowerShell / Git Bash / WSL / CMD）的命令 + 一行简短注释，流式回填至 `WarpInput` 编辑区，**不污染时间线**，用户确认后直接回车执行。
2. **上下文胶囊栏（`ContextAttachment`）**：
   ```rust
   #[derive(Debug, Clone, Serialize, Deserialize)]
   pub enum ContextAttachment {
       Block { block_id: BlockId, command_preview: String, exit_code: Option<i32> },
       File { path: PathBuf, line_range: Option<(usize, usize)> },
       GitDiff { staged: bool },
       PaneOutput { pane_id: PaneId, label: String },
   }
   ```
   - 在 `WarpInput` 中键入 `@` 弹出统一浮层（复用现有 `CompletionPopup` 渲染框架），支持模糊搜索仓库文件、历史 `Block`、当前分屏与 Git 变更；
   - 历史 Terminal Block 上的 **「✦ 问 AI / 诊断报错」** 改为直接把该 Block 挂载为当前 Pane 输入框的 `@block` 胶囊并切换为 `Agent` 模式（失败块支持“一键立即诊断”直接发起内联回合）。
3. **斜杠命令浮层（`/`）**：
   - 键首输入 `/` 弹出动作菜单：`/plan`（开启规划模式）、`/diagnose`（只读问答）、`/execute`（动手执行）、`/clear`（新建干净会话上下文，保留历史时间线可读）、`/compact`（立即压缩上下文）、`/rules`（查看当前生效规则）以及 `.wmux.toml` 中定义的自定义 Workflows。

---

### 3.3 Agent 引擎增强：Plan Mode + 分级路由 + Rules + MCP 按需发现

1. **新增 `AiAgentMode::Plan`（`config.rs` / `ai_runner.rs`）**：
   - 在 `Plan` 模式下，工具集自动限定为只读工具（`readonly_tool_definitions` + `search_symbols`），引导模型产出结构化计划（目标、改动清单、步骤、验收命令）；
   - 产出后挂起为 `PendingAgentAction::PlanApproval { plan_markdown, editable_notes }`，在时间线内联渲染 **Plan 卡片**，提供「✓ 批准并执行」「✎ 补充修改意见」「✕ 取消」；
   - 批准后自动切换到 `Execute` 模式执行，并将默认自动步数上限从 `6` 提升为可配置项 `max_execute_steps = 24`（配合已有的 `TurnToolLoopGuard` 防死循环熔断）。
2. **分级模型路由（`config.rs` `AiConfig` 增量扩展，向后兼容）**：
   ```toml
   [ai]
   fast_profile = "qwen-turbo"     # 可选：用于 NL2Cmd、Ghost 补全、MCP 预筛
   plan_profile = "claude-opus"    # 可选：用于 /plan 复杂规划
   execute_profile = "claude-sonnet" # 可选：用于多步编码执行
   max_execute_steps = 24
   ghost_suggestions = true
   ```
   未配置任何角色 Profile 时，全部自动回退至现有 `active_profile` / 默认 `[ai]` 配置，零迁移成本。
3. **项目 Rules 与参数化 Workflows（新建 `crates/wmux-app/src/project_rules.rs`）**：
   - 自动按优先级加载仓库根目录及上级目录的 `AGENTS.md`、`CLAUDE.md`、`.wmux/rules/*.md`（总字节上限如 16KB，按文件 mtime 缓存），注入 `build_agent_system_prompt_for_mode`；
   - 扩展 `.wmux.toml` 支持 `[[workflows]]`（`name` / `description` / `command` 含 `{{param}}` 占位符），可在 `/` 菜单一键填入 `WarpInput` 或供 AI 复用。
4. **Active AI：幽灵命令补全（Ghost Text）**：
   - 仅在 `WarpInput` 空闲聚焦且开启 `ghost_suggestions = true` 时生效；
   - 触发时机：上个 Block 刚结束（尤其是失败或 `git status` 等探索命令后），或用户输入停顿 `350ms`；
   - 强约束：单 Pane 最多 1 个在途预测请求、任意按键立即 `cancel_flag` 取消、不阻塞主渲染线程、严格走 `fast_profile` 与极短 `max_tokens = 96`；命中后在光标右侧渲染低透明度文本，行尾按 `→` 一键采纳。
5. **MCP 动态工具发现（`mcp_client.rs` + `ai_tools.rs`）**：
   - 已发现 MCP 工具总数 `≤ 15`：保持现状直接注入模型；
   - 总数 `> 15`：仅向模型暴露 1 个内置元工具 `search_mcp_tools { query, limit }`，用纯 Rust 轻量关键词/BM25 匹配本地缓存的 `McpToolSpec` 列表，命中后将该回合选中的工具 Schema 动态并入后续步骤的 `tools` 数组，彻底解决多 MCP Server 下的 Token 膨胀。
6. **Worktree 感知本地代码索引（新建 `crates/wmux-app/src/repo_index.rs`）**：
   - 按 `repo_root`（兼容 Git Worktree 独立路径）后台 `spawn_blocking` 扫描并缓存项目文件清单（尊重 `.gitignore` 与现有 `IGNORED_DIRS`）及轻量正则符号索引（Rust/TS/JS/Python/Go 函数与类型定义）；
   - 同时赋能两个场景：`WarpInput` 中 `@file` 毫秒级模糊补全，以及新增内置只读工具 `search_symbols` 加速大仓库定位。

---

## 四、分阶段落地里程碑（5 个里程碑 · 可独立交付验收）

> 每个里程碑均可独立编译、测试并直接体验到可见收益，风险严格隔离。

### Milestone 1：Pane 级内联时间线 + 混合渲染底座（核心地基）
| 任务 | 涉及文件 | 核心改动与验收 |
| --- | --- | --- |
| **M1.1** Pane 级 Agent 会话与时间线模型 | `ui/ai_session.rs`<br>`ui/block_state.rs` | 引入 `TimelineKey`、`InlineAgentTurn` 与 `PaneAgentSession`（按 `PaneId` 存储，支持旧版 `WorkspaceId` 会话只读兼容）；泛化 `measured_heights` / `selected_block` / `pending_scroll_to_block`。 |
| **M1.2** `block_view.rs` 混合卡片流渲染 | `ui/block_view.rs`<br>`ui/ai_panel.rs` | 抽离 `ai_panel.rs` 中的气泡、工具步与审批卡片为共享渲染组件；在 `block_view.rs` 虚拟列表中穿插渲染 `TerminalBlock` 与 `InlineAgentTurn`（含流式输出、内联命令/Diff 审批、吸顶与 `Ctrl+↑/↓` 跨块导航）。 |
| **M1.3** `ai_runner.rs` 绑定当前 Pane & Mission Control 联动 | `ui/ai_runner.rs`<br>`ui/mission_control.rs`<br>`ui/app_view.rs` | 让每个 Pane 可独立并发运行 Agent；Agent 执行的 `run_command` 产生的 `CommandBlock` 自动关联回所属 `InlineAgentTurn`；Mission Control 实时聚合所有 Pane 的 AI 运行态与待审批状态。 |
| **M1.4** 侧边栏降级为可选「审查与历史抽屉」 | `ui/ai_panel.rs`<br>`ui/top_bar.rs` | `Ctrl+Shift+I` 保留为开关右侧抽屉（展示多文件 Diff 汇总、Undo 栈、会话历史），默认关闭以把画布留给内联时间线。 |

**M1 验收标准**：在左右两个分屏中可同时内联运行 2 个互不干扰的 Agent；审批 Diff/命令直接在分屏时间线内完成；切 `Classic` 模式与进出 `vim` 无异常；`cargo test --workspace` 全绿。

---

### Milestone 2：Universal Input（双模底部输入台 + NL2Cmd + `@` 胶囊）
| 任务 | 涉及文件 | 核心改动与验收 |
| --- | --- | --- |
| **M2.1** `WarpInput` 三态切换与意图分类接入 | `ui/warp_input.rs`<br>`ui/input_router.rs`<br>`ai.rs` | 接入 `WarpInputMode`（`Auto`/`Shell`/`Agent`）与 `Ctrl+I` 切换；实时调用 `classify_agent_input` 渲染模式边框与徽标；自然语言提交直接触发当前 Pane 内联 Agent 回合。 |
| **M2.2** `# ` 轻量命令生成（NL2Cmd） | `ui/warp_input.rs`<br>`ui/ai_runner.rs`<br>`ai.rs` | 识别 `# <意图>` 走轻量单轮提示词流式生成单条目标 Shell 命令，回填编辑器并附简短说明条，按 `Enter` 立即执行。 |
| **M2.3** `@` 上下文胶囊系统与单块一键挂载 | `ui/warp_input.rs`<br>`ui/block_view.rs`<br>`ui/ai_runner.rs` | 输入框支持 `@file` / `@block` / `@git` / `@pane` 浮层补全与胶囊增删；Block 卡片「问 AI / 诊断报错」改为直接挂载胶囊到底部输入台。 |

**M2 验收标准**：全程手不离底部 `WarpInput` 完成「输命令 → 报错 → 挂 `@block` 提问 → `# ` 生成修复命令回车执行」全闭环。

---

### Milestone 3：Plan Mode + 分级模型路由 + 项目 Rules / Workflows
| 任务 | 涉及文件 | 核心改动与验收 |
| --- | --- | --- |
| **M3.1** 分级模型 Profile 路由与步数配置 | `config.rs`<br>`ui/ai_settings_modal.rs`<br>`ui/ai_runner.rs` | `AiConfig` 新增 `fast_profile` / `plan_profile` / `execute_profile` / `max_execute_steps`；设置弹窗支持可视化下拉绑定。 |
| **M3.2** `/plan` 规划模式与内联计划审批卡 | `ui/ai_session.rs`<br>`ui/ai_runner.rs`<br>`ui/block_view.rs`<br>`ai.rs` | 实现只读调研 → 内联 Plan 卡片（支持批准执行 / 追加修正意见 / 取消）→ 自动转 `Execute` 阶段执行。 |
| **M3.3** Rules 自动发现与 `/` 斜杠命令 + Workflows | `project_rules.rs`（新建）<br>`crates/wmux-cli/src/project_config.rs`<br>`ui/warp_input.rs` | 自动加载 `AGENTS.md` / `CLAUDE.md` / `.wmux/rules/*.md` 注入 Prompt；扩展 `.wmux.toml` 支持 `[[workflows]]` 并接入 `/` 菜单。 |

**M3 验收标准**：输入 `/plan 重构某模块` 能先产出可读计划卡，批准后再按多步自动改码并跑测；仓库内放置 `AGENTS.md` 后 AI 自动遵循其中约束。

---

### Milestone 4：Active AI（Ghost Text 下一条命令预测 & 报错快修）
| 任务 | 涉及文件 | 核心改动与验收 |
| --- | --- | --- |
| **M4.1** 异步幽灵补全管线与防抖取消 | `ui/warp_input.rs`<br>`ui/ai_runner.rs`<br>`ai.rs` | 基于最近 2~3 个 Block 摘要 + 输入前缀异步请求 `fast_profile`；严格 350ms 防抖 + 按键即时取消 + 60s 结果缓存；在 `WarpInputLineElement` 行尾渲染半透明 Ghost Text，`→` 一键采纳。 |
| **M4.2** 报错块主动给一键修复命令 | `ui/block_view.rs`<br>`ui/ai_runner.rs` | 失败 Block 触发轻量修复建议（可配置开关），卡片头展示「⚡ 建议修复：`<cmd>` [填入] [诊断]」。 |

**M4 验收标准**：快速连续打字零卡顿、零多余请求；命令报错或 `git` 操作后能顺滑给出下一条建议并一键采纳。

---

### Milestone 5：Worktree 感知本地索引 + MCP 动态工具发现 + 全量门禁回归
| 任务 | 涉及文件 | 核心改动与验收 |
| --- | --- | --- |
| **M5.1** 轻量 Worktree 文件与符号索引 | `repo_index.rs`（新建）<br>`ai_tools.rs`<br>`ui/warp_input.rs` | 后台异步构建按 Worktree 隔离的文件树与轻量符号索引；接入 `@file` 毫秒补全与 `search_symbols` 只读工具。 |
| **M5.2** MCP 动态工具按需发现（`search_mcp_tools`） | `mcp_client.rs`<br>`ai_tools.rs`<br>`ui/ai_runner.rs` | MCP 工具 > 15 时自动启用元工具按需检索并动态注入当前回合工具 Schema，附单测验证 Token 缩减与调用闭环。 |
| **M5.3** 全量测试、性能压测与单文件静态链接门禁 | `crates/wmux-app/tests/`<br>`scripts/package.ps1` | 补齐内联时间线、Universal Input、Plan Mode、MCP 动态发现集成测试；通过 `cargo test --workspace`、`cargo clippy --workspace` 与 `dumpbin` 零外部 DLL 门禁。 |

---

## 五、关键风险与防呆设计

| 风险 | 应对策略 |
| --- | --- |
| **Agent 执行命令与用户手动操作抢占同一 PTY** | 沿用现有 `validate_approval_freshness` + `detect_pane_busy_reason`；当 Agent 正在当前 Pane 执行 `run_command` 时，`WarpInput` 自动退让为 `RunningBlock` 实时 PTY 活区，避免按键注入错位。 |
| **混合时间线在高频流式 Token 下触发全表重排掉帧** | 活跃流式 `InlineAgentTurn` 独立置于虚拟列表末尾（不反复失效历史块的 `measured_heights`），Markdown 分段解析按行/块增量节流刷新（≤ 30Hz）。 |
| **Auto 意图分类误判（把冷门 CLI 命令当成自然语言）** | 除静态命令表外，结合当前目录可执行文件/PATH 缓存预判；并在 `WarpInput` 实时高亮当前判定结果，提供 `Shift+Tab` 一键反悔覆盖，以及 `Shell` 锁定模式。 |
| **Ghost 补全泄露隐私或烧 Token** | 出站前强制经过 `redact_sensitive_tokens` 脱敏；默认仅在明确配置 `fast_profile` 或用户开启 `ghost_suggestions` 时激活，带防抖和单次极短 `max_tokens`。 |

---

## 六、待你确认的 2 个拍板点

1. **是否按 M1 → M5 的顺序直接推进？**（建议先落地 **M1 + M2**，完成后就能立刻在桌面端体验到“Warp 2.0 内联时间线 + 底部统一输入台 + `@` 胶囊 + `#` 生成命令”的完整核心形态）
2. **是否需要同时把这份设计方案落盘到仓库 `docs/warp-ai-inline-design-20261213.md`？**
