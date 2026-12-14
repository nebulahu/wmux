# `wmux` 类 Mac Warp 块状进程管理工作台 — 落地方案与任务拆解

> **生成日期**：2026-12-07  
> **基线版本**：`v0.7.3`（`PROTOCOL_VERSION = 5`，Workspace 4 Crate：`wmux-protocol` / `wmux-daemon` / `wmux-cli` / `wmux-app`）  
> **目标版本**：`v0.8.0`（`PROTOCOL_VERSION = 6`）  
> **定位**：基于现有 `wmux` 原生 GPU 渲染与 ConPTY 守护进程底座就地演进，打造 **Mac Warp 式独立命令/进程块（Blocks）+ 轻量进程洞察与管控** 体验。

---

## 一、目标与核心边界（共识锁定）

### 1.1 产品定位
在保留 `wmux` 零外部运行时依赖（单文件静态链接 `wmux.exe`）、多 Tab / 三层工作区隔离、真 `tmux` 后台守护进程及多 Pane AI 智能体的前提下，将单 Pane 交互升级为 **Warp 式块状进程管理体验**：
- 每条命令与长驻进程自动沉淀为可独立阅读、折叠、筛选、复制、重跑、停止/强杀/重启、单块问 AI 的 **Block 卡片**；
- 为长运行进程（开发服务器、构建任务、Coding Agent）提供低开销的 **Windows 子进程树洞察（进程名 / PID / 监听端口 / 内存占用）** 与可控生命周期操作；
- 将活跃进程态势自然融入现有 **左侧工作区栏** 与 **Mission Control（`Ctrl+Shift+M`）**，不额外叠加冗余窗口层级。

### 1.2 明确边界与输入模式取舍（Scope Guardrails）
- **空闲态 Warp 原生命令编辑器 + 运行态/交互态实时 PTY 无缝透传**（2026-12-08 决策升级）：
  - 在 Block 模式且 Shell 空闲等待命令时，底部提供真正的 **Warp 风格命令输入编辑器（`WarpInputEditor`）**：支持鼠标点击/拖选/双击选词/三击选行、多行 `Shift+Enter` 自动增高、Undo/Redo、命令语法着色、中文 IME 内联组合、`↑/↓` 历史切换（保留未发送草稿）、`Ctrl+R` 增量历史搜索与 `Tab` 路径/子命令/历史补全。
  - 一旦命令进入运行态（Running Block）、出现交互式提示（`y/N`、密码、REPL）、进入 Alt-Screen 全屏程序（`vim` / `htop` / `lazygit`）或切换到经典终端模式，**所有键盘、粘贴与 IME 事件 100% 透传给原生 ConPTY**；同时底部输入卡片右上角提供「原始 PTY」一键切换，随时可回退原生 PSReadLine / readline。
- **不做单画布多 PTY 并行卡片**：保持原版 Warp 的「单 Pane 顺序块流 + 分屏/Tab/工作区并行」模型。
- **不做跨重启日志落盘**：Block 历史仅驻留 `wmux-daemon` 内存（有界淘汰），避免构建日志膨胀与敏感输出误写入磁盘；仅在开启 `keep_daemon_on_close = true` 时随守护进程保活重连恢复。
- **不重构右侧 AI 侧边栏为画布内联对话**：保持现有多模型/MCP/Diff 审批右侧栏，改为在每个 Block 上提供「问 AI / 诊断报错」一键上下文注入。

---

## 二、总体技术架构设计

### 2.1 双层混合渲染与存储架构（核心设计）

为同时满足 **Warp 卡片流自由折叠/删除/筛选** 与 **原生 60+ FPS 终端 / TUI 零退化**，采用「**历史 Block 快照存储 + 实时 PTY 活区视图**」双层架构：

```mermaid
flowchart LR
    PTY["ConPTY / Shell\n(PS7 / WinPS / GitBash / WSL / CMD)"] --> OSC["OscScanner\n(OSC 133 A/B/C/D + 7 + 9;9)"]
    PTY --> TERM["alacritty_terminal\n(10,000 行经典滚动网格)"]
    OSC --> BSM["BlockStateMachine\n(命令边界 / 耗时 / AltScreen)"]
    TERM --> BSM
    BSM --> BSTORE["BlockStore (内存有界)\n≤200 块 / ≤10,000 行"]
    PROC["ProcessProbe (Windows FFI)\nToolhelp32 + PSAPI + Iphlpapi"] --> BSTORE
    TERM -->|"二进制增量帧 (10ms 合并)\nScreenDelta (含 alt_screen 位)"| UI["wmux-app GPUI"]
    BSTORE -->|"BlockUpserted / BlockRemoved\nProcessTelemetryUpdated"| UI
```

#### 三种 Pane 视图状态与无缝切换
1. **Block 卡片流模式（新建 Pane 默认开启，可 `config.toml` 配置或顶栏一键切回经典流）**：
   - **上方区域（历史 Block 列表）**：渲染 `BlockStore` 中已完成的不可变 `CommandBlock` 卡片列表（支持虚拟化滚动、Sticky Header 吸顶、单块折叠/展开/筛选/删除）。
   - **当前活跃块（Running Block）**：当 `OSC 133;C` 触发后，当前正在执行的进程渲染为列表底部带脉冲状态点的「运行中 Block」；其内容区直接切片渲染实时 `TerminalScreen`，并且 `input_router` 立即将全部按键、粘贴与 IME 透传给 PTY（保证进度条 `\r` 原地刷新、`claude`/`codex` 内联 TUI、交互输入 100% 实时）。当命令结束（`OSC 133;D;<code>`）时，Daemon 将该次命令在网格中产生的样式化行归档为不可变 `CommandBlock` 并恢复底部命令编辑器。
   - **底部 Warp 命令输入编辑器（`WarpInputEditor`）**：当 Shell 处于空闲等待输入（`OSC 133;A` ~ `133;B` 且无运行中块、非 Alt-Screen、未手动开启原始 PTY 回退）时，固定在卡片流最底部渲染独立的 Warp 风格文本编辑卡片（顶部元数据栏 + 语法着色多行编辑器 + 浮层 `Tab` 补全菜单 / `Ctrl+R` 历史搜索）。按下 `Enter` 后按目标 Shell（PowerShell / Bash·WSL / CMD）规范化编码并单次投递至 ConPTY（避免多余 `\r\n` 二次执行），随后立即切换为 Running Block 实时 PTY 视图。
2. **Alt-Screen 全屏透传模式（自动触发）**：
   - `TerminalEngine` 读取 `term.mode().contains(TermMode::ALT_SCREEN)`，通过 `ScreenDelta` 头部标志位（`hdr_flags` bit 3）实时下发。
   - 一旦进入 `ALT_SCREEN`（如 `vim`、`htop`、`lazygit`、`less`），Pane 自动无缝切换为整窗原生 `TerminalElement` 画布；退出 `ALT_SCREEN` 后自动回到 Block 卡片流，并将本次执行归档为一条带 `alt_screen_used = true` 摘要标记的历史 Block（不堆积花屏帧）。
3. **经典连续终端模式（手动切换）**：
   - 因为底层 `alacritty_terminal` 网格始终完整维护，用户随时可通过 Pane 顶栏按钮或快捷键（建议 `Ctrl+Shift+K` 或命令面板）在 **Block 视图 ↔ 经典流视图** 间瞬时无损切换。

### 2.2 全 Shell 精确 `OSC 133` 注入与降级方案

| Shell | 注入方式 | 发出信号 | 命令文本捕获方式 |
| --- | --- | --- | --- |
| **PowerShell 7 / Windows PowerShell** | 扩展 `POWERSHELL_OSC7_INIT`：在 `prompt` 内输出 `133;D;<ec>` + `133;A` + 原 Prompt + `133;B`；通过 `PSReadLine` `Set-PSReadLineKeyHandler -Key Enter`（若无 PSReadLine 则包装 `PSConsoleHostReadLine`）在提交瞬间输出 `133;C` 并携带 URL 编码/Base64 安全转义的命令行（或 `OSC 133;C;cmdline=...` 自定义扩展字段） | `A` / `B` / `C` / `D` | Hook 直接上报命令行 + 网格回退提取 |
| **Git Bash / WSL (`bash`)** | 扩展 `PROMPT_COMMAND` 输出 `133;D;$?`、`OSC 7`、`133;A`；通过 `PS1` 末尾追加 `\[133;B\]`；通过 `PS0`（Bash ≥ 4.4 原生支持，零 `DEBUG` trap 副作用）输出 `133;C` | `A` / `B` / `C` / `D` | 从 `133;B` 到 `133;C` 间的终端行提取，或 `history 1` 补全 |
| **WSL (`zsh`)** | 探测默认 Shell 为 `zsh` 时通过 `ZDOTDIR` 轻量包装或 `precmd`/`preexec` 钩子发出 `133;A/B/C/D`（保留用户原 `~/.zshrc`） | `A` / `B` / `C` / `D` | `preexec` `$1` 直接上报 |
| **CMD (`cmd.exe`)** | 保持非侵入 `PROMPT` 注入 `OSC 9;9;"$p"` + `OSC 133;A` / `133;B`；**启发式成块**：记录用户按下 Enter 提交的非空命令文本触发合成 `CommandStarted`，下次收到 `OSC 9;9`（Prompt 返回）触发合成 `CommandFinished`（退出码未知显示 `•`）。提供一键切经典流。 | `A` / `B` + 合成 `C` / `D` | Enter 提交时从当前 Prompt 行截取 |
| **SSH / `docker exec` 等嵌套会话** | 归属于外层 `ssh` / `docker` 命令所在的「运行中 Block」；若远端 Shell 本身已配置 `OSC 133`，`OscScanner` 自动识别并继续切块；否则整段会话作为单个可交互 Running Block，支持随时一键全屏展开。 | 跟随外层或透传远端 | 外层命令名（如 `ssh prod-01`） |

> **安全边界**：Shell 注入不得修改用户宿主配置文件（`$PROFILE` / `~/.bashrc` / `~/.zshrc`）；命令行上报中的控制字符必须做转义或过滤，防止恶意输出伪造 `OSC 133` 注入假命令。

### 2.3 数据模型与 IPC 协议升级（`PROTOCOL_VERSION: 5 → 6`）

#### 新增核心模型（`crates/wmux-protocol/src/model.rs`）
- `BlockId(pub u64)`（每 Pane 单调递增）
- `BlockState`：`Running` / `Completed { exit_code: Option<i32> }` / `Cancelled`
- `ProcessTelemetry`：
  ```rust
  pub struct ProcessTelemetry {
      pub pid: u32,
      pub name: String,
      pub memory_bytes: u64,
      pub listening_ports: Vec<u16>,
      pub child_count: u16,
  }
  ```
- `BlockLine`：紧凑存储一行终端渲染数据（`Vec<BlockSpan>`：`text` + `fg` + `bg` + `CellFlags`，避免每格重复存 `TerminalCell` 降低内存 5~10 倍）
- `CommandBlockSummary`（轻量元数据，用于列表、侧边栏与 Mission Control）：
  - `id`、`pane_id`、`command`、`cwd`、`git_branch`、`state`、`started_at_ms`、`finished_at_ms`、`total_lines`、`truncated_head_lines`、`alt_screen_used`、`process: Option<ProcessTelemetry>`
- `CommandBlock`（完整块，含 `summary` + `lines: Vec<BlockLine>`）
- `PaneViewMode`：`Blocks`（默认） / `Classic`
- `PaneInfo` 扩展轻量字段：`active_block: Option<CommandBlockSummary>`（供侧边栏与 Mission Control 零额外往返直接读取活跃进程/端口/PID/内存）
- `TerminalScreen` / `TerminalScreenDelta` 扩展：`alt_screen: bool`、`active_region_start_abs_line: Option<u64>`（`BINARY_SCREEN_DELTA_MAGIC` 的 `hdr_flags` bit 3 承载 `alt_screen`，保持二进制帧紧凑）

#### 新增 IPC 请求与事件（`crates/wmux-protocol/src/ipc.rs`）
- `ClientRequest`：
  - `GetPaneBlocks { pane_id: PaneId }` → `ServerResponse::PaneBlocks { pane_id, blocks: Vec<CommandBlock>, active_block: Option<CommandBlockSummary> }`
  - `DeleteBlock { pane_id: PaneId, block_id: BlockId }` → `ServerResponse::Ack`
  - `StopPaneProcess { pane_id: PaneId, force: bool }` → `ServerResponse::Ack`
    - `force = false`：向 PTY 写入 `\x03`（优雅 `Ctrl+C`）
    - `force = true`：强杀 `shell_pid` 之下全部后代子进程树，**严格排除 `shell_pid` 自身与 `conhost.exe`**，使底层 Shell 存活并返回 Prompt
  - `RestartPaneBlock { pane_id: PaneId, block_id: Option<BlockId> }` → `ServerResponse::Ack`
    - 若当前块正在运行：先发送优雅停止（短超时 1.5s 内未退则提示或按需强杀子进程树），等待 Prompt 就绪（或安全间隔）后重新下发该块命令；若针对历史已完成块且当前空闲，则直接重新执行该块命令
- `ServerEvent`：
  - `BlockUpserted { pane_id: PaneId, block: CommandBlock }`（历史归档完成或运行态关键状态变化时推送）
  - `BlockDeleted { pane_id: PaneId, block_id: BlockId }`
  - `ProcessTelemetryUpdated { pane_id: PaneId, block_id: BlockId, telemetry: Option<ProcessTelemetry> }`

### 2.4 Windows 轻量进程树、监听端口与内存探测（零外部依赖）

沿用 `crates/wmux-daemon/src/pty.rs` 的原生 Win32 FFI 风格（不新增重型第三方 crate，确保静态链接单文件门禁通过）：
1. **触发与节流策略**：
   - 仅当存在处于 `BlockState::Running` 且持续时间 **> 2 秒** 的 Pane 时才启动定时探测（周期 2.5 秒；无运行中长进程时 **0% CPU 开销**）。
   - 单次轮询中仅拍摄 **1 次** 全局进程快照与 TCP 监听表快照，在内存中一次性映射所有活跃 Pane，避免多 Pane 并行时重复调用系统 API。
2. **Win32 API 清单**（新建 `crates/wmux-daemon/src/process_probe.rs`）：
   - **子进程树构建**：`kernel32.dll` `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)` + `Process32FirstW` / `Process32NextW` 构建 `parent_pid -> Vec<(pid, exe_name)>`。
   - **主前台进程选择**：从 `shell_pid` 递归收集全部后代，过滤 `conhost.exe` / `OpenConsole.exe` 等终端宿主进程；优先选择持有监听端口或最深叶子/最高内存的用户进程作为主进程名与主 PID，并统计整棵子树的内存总和与 `child_count`。
   - **内存占用**：`kernel32.dll` `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `K32GetProcessMemoryInfo` 读取 `WorkingSetSize`（无法打开受保护进程时静默跳过，不报错）。
   - **监听端口探测**：`iphlpapi.dll` `GetExtendedTcpTable`（`AF_INET` + `AF_INET6`，`TCP_TABLE_OWNER_PID_LISTENER`）筛选所有 `MIB_TCP_STATE_LISTEN` 且 PID 属于该 Pane 子进程树的本地端口，去重排序后返回（大端转主机字节序 `u16::from_be`）。
   - **强杀子进程树保留 Shell**：`kill_child_processes_only(shell_pid)` 遍历后代并剔除 `shell_pid`、`std::process::id()` 及 `conhost.exe` / `OpenConsole.exe`，自底向上调用 `TerminateProcess`。

### 2.5 GPUI Block 卡片流交互与视觉规格（`crates/wmux-app`）

1. **单张 Block 卡片视觉结构**（适配现有 5 套内置主题 `Theme`）：
   - **左侧状态色条（3px）**：运行中（蓝色脉冲）/ 成功 `0`（绿色）/ 失败非 `0`（红色）/ 已取消（琥珀色）/ 未知（中性灰）。
   - **卡片头（Sticky Header，滚动长块时自动吸顶）**：
     - 左侧：状态图标 + 命令行文本（等宽粗体，超长单行截断悬停看全文）+ 目录短路径 / Git 分支胶囊；
     - 运行中进程扩展胶囊：主进程名 + `PID` + 可点击本地端口按钮（如 `:3000 ↗` 点击打开 `http://localhost:3000`）+ 内存（如 `148 MB`）+ 实时计时器（`01m 24s`）；
     - 右侧操作条（运行中常驻关键按钮，历史块悬停/选中展示）：
       - 运行中：**停止（`Ctrl+C`）** / **强杀（☠）** / **重启（↻）** / **全屏展开** / **折叠**
       - 已完成：**复制命令** / **复制输出** / **重跑（↻）** / **问 AI（✦）**（失败块醒目标红为「诊断报错」） / **块内筛选（🔍）** / **折叠** / **删除（×）**
   - **卡片内容区**：
     - 保留完整 ANSI 颜色、粗体/斜体/下划线、`http(s)://` 可点击链接、文本拖选复制；
     - **长输出自动收起**：历史块行数 > `config.blocks.auto_collapse_lines`（默认 `200`）时，默认展示首 10 行 + 折叠条「… 已收起 N 行 · 展开全部 / 仅看报错 / 块内筛选 …」+ 尾 20 行；
     - **块内筛选**：支持输入关键字实时过滤匹配行，或一键切换「仅看报错（匹配 `error` / `fail` / `panic` / `exception` / `traceback` / 非零退出上下文）」；
     - **Alt-Screen 摘要块**：显示「已运行全屏交互程序 `<cmd>`（耗时 `Xm Ys`，退出码 `0`）」，可一键重跑或删除。
2. **底部 Warp 命令输入编辑器交互规格（`crates/wmux-app/src/ui/warp_input.rs`）**：
   - **触发条件与零冲突透传**：仅在 `PaneViewMode::Blocks` 且当前 Pane 空闲（无 Running Block、非 `alt_screen`、非全屏展开、未开启 `raw_pty_override`）时激活；Running Block、交互式输入、Alt-Screen 与 Classic 模式均自动透传全部按键至 ConPTY。
   - **顶部元信息与快捷切换**：展示短 CWD 路径胶囊、Git 分支徽标、Shell 标识、操作提示（`Shift+Enter 换行 · Tab 补全 · Ctrl+R 历史`）及「原始 PTY」一键回退按钮。
   - **完整文本编辑能力**：
     - UTF-8 / 宽字符与组合字符安全光标与选区（`cursor` / `anchor`），支持鼠标精准定位、拖选、双击选词、三击选行；
     - 支持方向键、`Ctrl+←/→` 按词跳转、`Home/End`、`Shift+方向键` 扩选、`Ctrl+A/C/X/V`、`Backspace/Delete`、`Ctrl+Backspace/Delete` 删词、`Ctrl+Z` 撤销与 `Ctrl+Y / Ctrl+Shift+Z` 重做；无选区按 `Ctrl+C` 时优先清空草稿，缓冲为空时透传 `\x03` 中断信号；
     - `Shift+Enter` 插入换行并平滑增高（超出最大可见行数时支持滚轮滚动）；`Enter` 提交执行；内联渲染中文/CJK IME 组合文本（带下划线并精准上报候选窗坐标）；
     - 轻量 Shell 语法着色（命令名、参数标志、引号字符串、管道/重定向符、环境变量、注释）自适应 5 套内置主题。
   - **历史与增量搜索（`Ctrl+R`）**：每 Pane 独立历史（自动从已完成 Block 初始化并去重）；首行按 `↑` / 末行按 `↓` 翻阅历史并无损保留未发送草稿；`Ctrl+R` 在输入卡上方弹出增量历史搜索面板（子串 + 模糊匹配、`↑/↓/Ctrl+R` 切换、`Enter` 填入编辑器、`Esc` 取消）。
   - **轻量 `Tab` 补全浮层**：基于当前光标词元计算相对 `cwd` 的有界目录/文件补全（目录带尾部路径分隔符、含空格自动加引号）、常用 CLI 子命令补全（`git` / `cargo` / `npm` / `docker` / `kubectl` / `wmux` 等）及历史前缀匹配；在输入卡上方渲染浮层菜单，`↑/↓/Tab` 切换、`Enter` 或点击应用、`Esc` 关闭。
   - **跨 Shell 安全提交编码**：`format_submission_for_shell` 针对 PowerShell、Git Bash / WSL 与 CMD 分别规整多行命令并统一以单个 `\r` 结尾，杜绝 ConPTY 下 `\r\n` 导致的二次执行。
3. **键盘跨块导航与快捷键**（可在 `config.toml` 自定义）：
   - `Ctrl+Up` / `Ctrl+Down`（或 `Alt+Shift+Up/Down` 避开现有 `Alt+方向键` 分屏切换）：在 Block 卡片间切换选中焦点并滚入视野；
   - 选中某 Block 时：`Space` / `Enter` 折叠或展开、`c` 复制输出、`r` 重跑、`i` 问 AI、`Delete` 删除块、`Esc` 立即归还焦点到底部命令输入编辑器（或原生 PTY）；
   - `Ctrl+Shift+V` / 常规字符键：只要在 Block 列表浏览态按下普通输入字符，自动跳回底部输入区并输入，不打断输入流。
4. **全局进程总览集成**：
   - **左侧栏（`sidebar.rs`）**：Workspace 条目下方新增紧凑活跃进程行（如 `● node :3000 · 142MB` + 悬停一键停止 `■` 按钮；多 Pane 同时运行时显示主活跃进程 + `+N` 计数）。
   - **态势总控台（`mission_control.rs`，`Ctrl+Shift+M`）**：
     - 升级卡片元数据与分组（待审批/待输入 → 报错失败 → 运行中进程 → 已完成未读 → 空闲）；
     - 每张运行中卡片展示当前命令行、主进程名/PID、**可点击监听端口徽标**、内存占用、已运行时长与末尾 3 行实时输出；
     - 卡片底部直接提供 **「直达分屏 / 停止 / 强杀 / 重启」** 操作按钮。
5. **配置项扩展（`config.toml` `[blocks]` 节，支持热重载）**：
   - `enabled_by_default = true`
   - `auto_collapse_lines = 200`
   - `max_blocks_per_pane = 200`
   - `max_lines_per_pane = 10000`
   - `process_probe_delay_ms = 2000`

---

## 三、精细小任务拆解（WBS：4 个里程碑 · 16 个可独立验证子任务）

> 遵循仓库既有研发门禁：每个任务遵循 **最小闭环 + 单元/集成测试先行或同步覆盖 + `cargo test` 验证**，任务间依赖清晰、单次 PR/提交体量可控。

### Milestone 1：协议层与 Daemon Block 状态机（`wmux-protocol` + `wmux-daemon`）

| 任务 ID | 任务名称 | 核心改动文件 | 依赖 | 具体实现要点与验收标准 |
| --- | --- | --- | --- | --- |
| **T1** | 协议数据模型与 IPC v6 扩展 | `crates/wmux-protocol/src/model.rs`<br>`crates/wmux-protocol/src/ipc.rs`<br>`crates/wmux-protocol/tests/ipc_and_snapshot.rs` | 无 | 新增 `BlockId`、`BlockState`、`ProcessTelemetry`、`BlockSpan`/`BlockLine`、`CommandBlockSummary`、`CommandBlock`、`PaneViewMode`；扩展 `PaneInfo.active_block` 与 `TerminalScreen`/`TerminalScreenDelta.alt_screen`（复用二进制 `hdr_flags` bit 3）；新增 4 个 `ClientRequest` 与 3 个 `ServerEvent`；升级 `PROTOCOL_VERSION = 6`。<br>**验收**：编解码单测全过，二进制 delta `alt_screen` 位往返无损。 |
| **T2** | `OscScanner` 补全 `OSC 133;A/B/C/D` 与命令文本解析 | `crates/wmux-daemon/src/terminal.rs`<br>`crates/wmux-daemon/tests/terminal_engine.rs` | T1 | 扩展 `TerminalSignal` 支持 `PromptStarted (133;A)`、`CommandInputStarted (133;B)`、`CommandStarted { command: Option<String> } (133;C)`、`CommandFinished { exit_code } (133;D)`；支持安全解码 `133;C;cmdline=<percent-encoded>`；暴露 `TerminalEngine::is_alt_screen()` 并写入 `ScreenDelta`。<br>**验收**：分片 TCP/PTY 字节流下 OSC 133 A/B/C/D、非法 UTF-8 与超长 OSC 边界单测通过。 |
| **T3** | 全 Shell 完整 `OSC 133` 钩子注入（PS7 / WinPS / Git Bash / WSL / CMD） | `crates/wmux-daemon/src/shells.rs`<br>`crates/wmux-daemon/tests/conpty_and_pipe.rs` | T2 | 1. PS7/WinPS：`prompt` 输出 `133;D` + `133;A` + 原 Prompt + `133;B`，Hook Enter 提交输出 `133;C;cmdline=...`（保留 `PSReadLine` 体验，兼容无 PSReadLine 回退）；<br>2. Git Bash / WSL bash：`PROMPT_COMMAND` + `PS1` + `PS0` 输出 `A/B/C/D`；WSL 检测 zsh 时注入 `precmd`/`preexec`；<br>3. CMD：保留 `OSC 9;9` 并附加 `133;A/B` 标记。<br>**验收**：在 ConPTY 集成测试中验证 PS / Git Bash / CMD 启动不报错、连续执行成功与失败命令准确收到完整生命周期信号且不污染用户 Prompt。 |
| **T4** | `BlockStore` 与 `BlockStateMachine`（归档、有界淘汰与 CMD 启发式） | `crates/wmux-daemon/src/blocks.rs`（新建）<br>`crates/wmux-daemon/src/terminal.rs`<br>`crates/wmux-daemon/tests/terminal_engine.rs` | T2 | 实现每 Pane 内存态 `BlockStore`：追踪 `PromptStarted -> InputStarted -> Running -> Completed` 状态转换；命令开始时记录起始绝对行号与起始时间戳，结束时从 `alacritty_terminal` 抽取样式化 `BlockLine`（合并相邻同样式单元格为 `BlockSpan`）；落实有界配额（`≤200` 块 / `≤10,000` 行，单块超 `5,000` 行保留首尾并记截断数）；实现 `alt_screen` 标记与 CMD Enter 启发式回退；支持按 `BlockId` 删除。<br>**验收**：覆盖正常命令、空回车、连续高频输出、超限淘汰、Alt-Screen 进出、CMD 启发式与删除块的完整单元测试。 |
| **T5** | Daemon IPC 路由与事件广播接入 | `crates/wmux-daemon/src/state.rs`<br>`crates/wmux-daemon/tests/daemon_service.rs` | T3, T4 | 在 `DaemonState` 接入 `GetPaneBlocks`、`DeleteBlock`，维护 `PaneInfo.active_block` 同步更新并在命令归档/删除时向订阅客户端广播 `BlockUpserted` / `BlockDeleted`；`keep_daemon_on_close` 重连后调用 `GetPaneBlocks` 即可恢复全部内存块。<br>**验收**：模拟客户端订阅验证事件顺序正确、`GetPaneBlocks` 返回与实际执行一致。 |

---

### Milestone 2：Windows 子进程树洞察与进程管控（`wmux-daemon` + `wmux-cli`）

| 任务 ID | 任务名称 | 核心改动文件 | 依赖 | 具体实现要点与验收标准 |
| --- | --- | --- | --- | --- |
| **T6** | Windows 子进程树、内存与 TCP 监听端口探测模块 | `crates/wmux-daemon/src/process_probe.rs`（新建）<br>`crates/wmux-daemon/src/pty.rs`<br>`crates/wmux-daemon/src/lib.rs` | T1 | 暴露 `PtyHandle::shell_pid(&self) -> Option<u32>`；基于原生 Win32 FFI（`kernel32` Toolhelp32 + `K32GetProcessMemoryInfo` + `iphlpapi` `GetExtendedTcpTable` IPv4/IPv6）实现单次快照批量解析多个 `shell_pid` 的后代树、主进程名/PID、工作集内存汇总与监听端口列表；非 Windows 平台提供空桩。<br>**验收**：集成测试拉起一个本地监听随机端口的子进程，准确探测到子进程名、PID、监听端口及非零内存，且过滤掉 `conhost.exe`。 |
| **T7** | 优雅停止 / 强杀子进程树（保活 Shell）/ 一键重启 | `crates/wmux-daemon/src/process_probe.rs`<br>`crates/wmux-daemon/src/state.rs`<br>`crates/wmux-daemon/tests/daemon_service.rs` | T5, T6 | 实现 `kill_child_processes_only(shell_pid)`（严格排除 `shell_pid`、daemon PID 与 `conhost`）；接入 `StopPaneProcess { force }` 与 `RestartPaneBlock { block_id }`：优雅停止发送 `\x03`，强杀清除子进程树并保持 Shell 可继续接收命令，重启则先停当前运行块再重新投递原命令并附带目录检查提示。<br>**验收**：测试对一个模拟死循环子进程执行 `force = true` 强杀后，子进程退出而同一 Pane 的 Shell 仍能正常执行下一条 `echo ok`。 |
| **T8** | 2 秒延迟异步进程探测调度器与事件节流 | `crates/wmux-daemon/src/state.rs`<br>`crates/wmux-daemon/tests/daemon_service.rs` | T6, T7 | 后台 Tokio 定时任务每 2.5s 检查一次：仅对 `Running` 且持续 `> 2s` 的 Pane 执行单次批量快照探测；采用 `spawn_blocking` 避免阻塞异步 IPC 事件循环；仅在 `ProcessTelemetry` 发生实质变化（进程/端口变更或内存波动超阈值）时更新 `PaneInfo.active_block` 并广播 `ProcessTelemetryUpdated`。<br>**验收**：空闲态零探测；短命令（`<2s`）不触发探测；长驻服务启动后 3~5s 内推到客户端并带端口号。 |

---

### Milestone 3：GPUI Block 卡片流渲染与交互（`wmux-app`）

| 任务 ID | 任务名称 | 核心改动文件 | 依赖 | 具体实现要点与验收标准 |
| --- | --- | --- | --- | --- |
| **T9** | 前端配置、快捷键与状态桥接（`config` + `bridge` + `app_view` 状态） | `crates/wmux-app/src/config.rs`<br>`crates/wmux-app/src/ui/bridge.rs`<br>`crates/wmux-app/src/ui/app_view.rs`<br>`crates/wmux-app/tests/config_and_keymap.rs` | T5, T8 | 新增 `[blocks]` 配置节（`enabled_by_default` / `auto_collapse_lines` / `max_blocks_per_pane` / `process_probe_delay_ms`，接入热重载）；新增 `AppAction::TogglePaneViewMode`、`SelectPrevBlock`、`SelectNextBlock`；在 `WmuxApp` 维护每 Pane 的 `blocks` 缓存、`view_mode`、每块折叠态与筛选态，并在切换/聚焦 Pane 时按需拉取 `GetPaneBlocks` 与响应 `BlockUpserted`/`BlockDeleted`/`ProcessTelemetryUpdated`。<br>**验收**：配置解析/默认值/热重载单测通过。 |
| **T10** | 样式化 `BlockLine` 渲染组件与独立 Block 卡片 UI | `crates/wmux-app/src/ui/block_view.rs`（新建）<br>`crates/wmux-app/src/ui/block_element.rs`（新建）<br>`crates/wmux-app/src/ui/theme.rs` | T9 | 复用 `terminal_element.rs` 的等宽字体解析、色彩与链接识别逻辑，打造轻量 `BlockElement`（支持 ANSI 颜色、粗斜下划线、拖选文本、点击 `http(s)://` 链接）；实现单张 Block 卡片（3px 状态色条、卡片头元数据、运行中 PID/可点击端口 `:port ↗`/内存/计时器、悬停操作栏、Alt-Screen 摘要卡样式），并在 5 套内置主题下补充卡片表面与边框色 Token。<br>**验收**：5 套主题下对比度清晰，样式渲染、宽字符对齐与链接点击测试通过。 |
| **T11** | Block 滚动容器、Sticky Header（吸顶头）与长输出折叠/块内筛选 | `crates/wmux-app/src/ui/block_view.rs`<br>`crates/wmux-app/src/ui/split_view.rs` | T10 | 构建虚拟化/按需渲染的 Block 卡片流容器：滚动进入某个长 Block 中部时在 Pane 顶部自动渲染当前跨越视口顶部的 Sticky Header；实现历史块超 `200` 行默认折叠尾行（显示首 10 + 折叠条 + 尾 20）；实现块内关键字筛选与「仅看报错」高亮过滤；自动滚底（用户在底部时跟随新输出，向上翻阅时锁住视口并展示「回到底部」浮钮）。<br>**验收**：单 Pane 200 个块 + 5,000 行长输出滚动流畅无明显掉帧，吸顶头随滚动精准切换。 |
| **T12** | 底部原生 PTY 输入区、运行中活区切片与 Alt-Screen / 经典流无缝切换 | `crates/wmux-app/src/ui/block_view.rs`<br>`crates/wmux-app/src/ui/terminal_element.rs`<br>`crates/wmux-app/src/ui/input_router.rs`<br>`crates/wmux-app/src/ui/split_view.rs` | T11 | 1. 底部 Prompt Dock 与当前 Running Block 活区直接挂载实时 `TerminalScreen` 切片（只展示自当前 Prompt/命令起始行起的有效行，保留原生光标、IME 与 PSReadLine 体验）；<br>2. 收到 `alt_screen == true` 时自动切全屏 `TerminalElement`，退出后自动回 Block 流；<br>3. Pane 顶栏提供「块视图 / 经典流」一键切换按钮与运行中「全屏展开」按钮。<br>**验收**：在 PowerShell 中实测 Tab 补全、多行输入、中文 IME、`y/N` 确认、`vim` 进出及切回经典流均无错位。 |
| **T13** | 单块高频操作闭环（复制 / 重跑 / 停止强杀重启 / 问 AI / 键盘跨块导航） | `crates/wmux-app/src/ui/block_view.rs`<br>`crates/wmux-app/src/ui/input_router.rs`<br>`crates/wmux-app/src/ui/ai_panel.rs` | T12 | 打通所有单块操作：复制命令、复制纯文本输出、重跑（历史块直接执行 / 运行中块触发 `RestartPaneBlock`）、停止/强杀、删除块；**问 AI / 诊断报错** 一键打开右侧 AI 侧边栏并注入结构化上下文（命令 + CWD + 退出码 + 截断后的完整输出）；打通 `Ctrl+Up/Down` 跨块选中、`Space` 折叠、`Esc` 或任意普通输入键瞬间归还焦点到底部 PTY。<br>**验收**：键盘流与鼠标流操作均不丢失焦点，失败块「诊断报错」正确带入上下文。 |

---

### Milestone 4：全局进程总览集成与端到端验证（`wmux-app` + 发布门禁）

| 任务 ID | 任务名称 | 核心改动文件 | 依赖 | 具体实现要点与验收标准 |
| --- | --- | --- | --- | --- |
| **T14** | 左侧栏 Workspace 活跃进程摘要与一键停止 | `crates/wmux-app/src/ui/sidebar.rs` | T9 | 在左侧栏每个 Workspace 条目下展示当前活跃 Running Block 摘要（如 `● node :3000 · 142MB`，多 Pane 运行时附带 `+N`）；悬停显示快速「停止（`Ctrl+C`）」图标按钮；点击端口直接默认浏览器打开 `http://localhost:<port>`。<br>**验收**：工作区切换、多 Pane 并行运行与停止后徽标实时刷新，无界面抖动。 |
| **T15** | Mission Control 升级为「进程与 Agent 总控台」 | `crates/wmux-app/src/ui/mission_control.rs`<br>`crates/wmux-app/src/ui/top_bar.rs`<br>`crates/wmux-app/tests/v06_features.rs` | T9, T13 | 扩展 `MissionControlEntry` 纳入 `active_block`（命令行、主进程名/PID、监听端口列表、内存占用、运行时长）；支持按状态筛选/分组（全部 / 运行中进程 / 待关注 / 报错）；每张卡片直接提供 **直达分屏 / 点击打开端口 / 优雅停止 / 强杀子进程树 / 一键重启** 操作，并更新顶栏计数徽标提示。<br>**验收**：跨 Tab 进程总览排序准确、在看板中直接停止/重启进程后状态实时联动更新。 |
| **T16** | 全量自动化测试、真实桌面手测与静态依赖门禁回归 | `crates/wmux-app/tests/`<br>`docs/guide` / `README.md`<br>`scripts/package.ps1` | T14, T15 | 补充前端与 Daemon 端到端集成测试（Block 生命周期、进程探测、Mission Control 操作、快捷键与主题回归）；运行 `cargo test --workspace` 与 `cargo clippy --workspace`；校验 Release 静态链接（`dumpbin` 零外部非系统 DLL，确保新增 `iphlpapi.dll` 属 Windows 系统内建库）并更新 `README.md` 与快捷键说明弹窗。<br>**验收**：全量测试绿灯、Release 打包通过零外部依赖门禁。 |

---

## 四、关键技术风险与前置兜底策略

| 风险点 | 潜在问题 | 设计兜底 |
| --- | --- | --- |
| **Windows ConPTY 屏幕重绘与 `OSC 133` 时序偏移** | ConPTY 会合成 VT 序列，偶尔把 `OSC 133` 与换行符打包在同一批字节里，导致记录的起始行号偏移 1 行 | `OscScanner` 与 `alacritty_terminal` 按字节切片分段推进（遇到 `133;A/B/C/D` 立即切段先 `advance` 前置字节，再采样精确光标绝对行号），彻底消除行偏移。 |
| **PSReadLine 兼容性差异** | Windows PowerShell 5.1 自带旧版 PSReadLine 与 PowerShell 7 新版 API 存在细微差异，或用户关闭了 PSReadLine | 初始化脚本采用 `try/catch` 探测 `Set-PSReadLineKeyHandler` 与 `[Microsoft.PowerShell.PSConsoleReadLine]`，不可用时自动降级到 `PSConsoleHostReadLine` 包装或 Prompt 级切块，确保永不报错阻断 Shell 启动。 |
| **长跑命令内存膨胀** | `docker logs -f` 或无限打印日志持续产生数万行 | 单块归档上限 `5,000` 行（保留首部上下文 + 尾部最新日志并标记已省略行数），单 Pane 总上限 `200` 块 / `10,000` 行，FIFO 淘汰最老已完成块。 |
| **强杀误伤宿主 Shell 或 ConHost** | 直接杀整个树会导致 Pane 退出变成 Exited | `kill_child_processes_only(shell_pid)` 显式跳过 `shell_pid`、`wmuxd` 自身 PID 与 `conhost.exe`/`OpenConsole.exe`，只终止业务子进程树。 |

---

## 五、推荐推进节奏

建议按 **M1（T1→T5） → M2（T6→T8） → M3（T9→T13） → M4（T14→T16）** 顺序逐个任务闭环交付：
- **M1 完成后**：`wmux-daemon` 已具备完整的多 Shell `OSC 133` 与内存 Block 状态机，可通过测试完整验证；
- **M2 完成后**：运行中进程的 PID / 端口 / 内存探测及停止/强杀/重启全部打通；
- **M3 完成后**：桌面端正式拥有类 Mac Warp 的 Block 卡片流、吸顶头、长输出折叠筛选与单块操作；
- **M4 完成后**：左侧栏与 Mission Control 总控台形成完整的「类 Warp 进程管理工作台」闭环。
