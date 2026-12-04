# `wmux` v0.4–v0.6 增量产品需求文档（Issues #6 ~ #10）

> **生成日期**：2026-12-03  
> **基线版本**：`v0.3.0`（Commit `45dd60c`，`PROTOCOL_VERSION = 3`）  
> **关联 GitHub Issues**：
> - [Issue #6 - UI 大模块解耦拆分与 IPC 脏行增量二进制传输优化](https://github.com/nebulahu/wmux/issues/6)
> - [Issue #7 - 终端内增量搜索、全局命令面板、拖拽重排/广播输入与配置热重载](https://github.com/nebulahu/wmux/issues/7)
> - [Issue #8 - 受控文件编辑 Diff 审批、会话持久化摘要、多模型/MCP 与全 Shell 集成](https://github.com/nebulahu/wmux/issues/8)
> - [Issue #9 - .wmux.toml 项目编排模板、Git Worktree 并行工作区与全局态势看板](https://github.com/nebulahu/wmux/issues/9)
> - [Issue #10 - 内置代码编辑器体验完善与包管理/安装分发体系](https://github.com/nebulahu/wmux/issues/10)

---

## 1. 总目标（Goal）与交付准则

### 1.1 北极星目标（Project Goal）
在严格保持 **`wmux` 零外部运行时依赖（`+crt-static` 双可执行文件便携分发）与高帧率原生 DirectX 体验** 的前提下，按 `#6 → #10` 顺序完成从「可用 AI 多标签终端」向 **「高性能、全闭环 AI 编码与多 Agent 并行研发指挥台」** 的跨越：
1. **底层稳健**：UI 模块职责解耦，高频屏幕同步升级为脏行增量 + 帧合并背压，消除高吞吐日志刷屏卡顿。
2. **日用高效**：补齐历史搜索、全局命令面板、拖拽排序、多窗格广播输入与主题/配置热重载。
3. **AI 闭环**：补齐受控文件修改与内联 Diff 审阅回滚、工作区会话持久化摘要、多模型/多协议/MCP 扩展以及 CMD/WSL 精确退出码感知。
4. **并行壁垒**：落地 `.wmux.toml` 声明式环境编排、Git Worktree 分支级隔离工作区与跨全局 Agent 态势看板（Mission Control）。
5. **开箱即用**：完善内置编辑器选区/撤销栈体验，打通一键用户 `PATH` 配置与自动化发布流水线。

### 1.2 全流程质量门禁
`Goal 锁定 → PRD 规格对齐 → 可行性与风险评估 → 任务清单确认 → TDD 编码实施 → 全量自动化测试 → 双轴 Code Review（Standards + Spec）→ 静态依赖核验与 Release 发布`。

---

## 2. 功能需求规格（Functional Requirements：FR-14 ~ FR-28）

### 2.1 Phase 1：架构解耦与渲染传输性能（对应 Issue #6）

- **FR-14：前端核心视图模块解耦**
  - 将 `crates/wmux-app/src/ui/app_view.rs` 拆分为顶栏（`top_bar`）、侧边栏（`sidebar`）、分屏容器与比例拖拽（`split_view`）、按键/粘贴/IME 路由（`input_router`）、上下文菜单（`context_menu`）与根状态组装模块；将 `ui/ai_panel.rs` 拆分为会话状态机（`ai_session`）、异步工具执行器（`ai_runner`）、配置弹窗（`ai_settings_modal`）与侧边栏视图。
  - **兼容性要求**：纯内部模块边界重构，现有快捷键、IPC 行为与 UI 像素表现 100% 保持一致。
- **FR-15：IPC 脏行增量同步（Dirty-Row Delta）与帧合并流控**
  - `wmux-protocol` 支持紧凑二进制增量屏幕帧 `TerminalScreenDelta`（仅传输变更行索引、紧凑单元格运行段、光标坐标、滚动偏移与序列号 `seq`），首次挂载、窗口尺寸变更或序列号失步时自动回退至全量基线帧。
  - `wmuxd` 对 PTY 高频输出实施 **8~16ms 窗口帧合并（Coalescing）**，并对非当前激活可见的后台 Pane 暂停实时屏幕帧广播（保留 OSC 状态/通知检测，聚焦时按需拉取最新屏幕）。
- **FR-16：终端几何字形与跨 DPI 细节优化**
  - 对常用 Box-Drawing 线框字符（`U+2500..=U+257F`）采用像素对齐几何图元自绘，消除不同行高与 DPI 下的断线缝隙；跨显示器缩放变化时自动刷新字形度量缓存并重算网格行列。

### 2.2 Phase 2：终端高频效率能力（对应 Issue #7）

- **FR-17：终端内增量搜索（`Ctrl+Shift+F`）**
  - 呼出右上角悬浮搜索条，支持在当前焦点 Pane 的可见屏幕及 `wmuxd` 10,000 行历史回滚缓冲区中检索文本，支持「区分大小写（`Aa`）」与「正则表达式（`.*`）」切换。
  - 实时展示 `当前命中 / 总命中数`；`Enter` / `Shift+Enter` 循环跳转下一处/上一处并自动调整 `display_offset` 将目标行滚入视野中心；终端画布高亮可见区域内全部匹配片段并突出显示当前激活匹配项；`Esc` 关闭搜索并归还焦点。
- **FR-18：全局命令面板（`Ctrl+Shift+P`）**
  - 呼出顶部居中模糊匹配面板，支持中英文子序列与首字母检索，统一调度四类动作：
    1. 跨顶部 Tab 与 Workspace 快速跳转（显示所属 Tab、路径与 Git 分支）；
    2. 指定特定 Shell Profile 在当前位置新建向右/向下分屏或新建 Tab；
    3. 触发全部内置 `AppAction`（显示对应快捷键提示）；
    4. 一键切换界面配色主题或打开 AI 设置 / 使用说明。
- **FR-19：Tab / Workspace 拖拽排序与多 Pane 广播输入**
  - 支持鼠标按住顶部 Tab 或左侧边栏 Workspace 卡片拖拽调整排列顺序，松手后实时同步 `wmuxd` 状态与 `snapshot.json` 顺序。
  - 支持通过命令面板或快捷键开启/关闭「当前分屏组广播输入（Broadcast Input）」（支持勾选参与广播的子集 Pane）：开启期间所有参与 Pane 显示醒目琥珀色边框与顶部状态条标识，键盘按键与粘贴内容同步下发至各目标 Pane。
- **FR-20：多套配色主题与 `config.toml` 热重载**
  - 内置至少 5 套精选配色方案：`Default Dark`、`Catppuccin Mocha`、`Tokyo Night`、`One Dark`、`GitHub Light`，覆盖 UI 框架色与终端默认前背景/光标色。
  - 后台监听 `%APPDATA%\wmux\config.toml` 保存变更（防抖 300ms）：当文件合法更新时，热刷新字体族、字号、行高、配色主题、快捷键映射与 AI 配置；若 TOML 存在语法错误，保留上一份有效配置并通过非阻塞横幅提示错误行号。

### 2.3 Phase 3：工作台 AI 智能体深度闭环（对应 Issue #8）

- **FR-21：受控文件修改工具（`edit_file` / `write_file`）与内联 Diff 审阅回滚**
  - 新增 `edit_file`（基于唯一 `old_text -> new_text` 块替换，保留原文件 CRLF/LF 行尾格式）与 `write_file`（创建或覆写文件）。
  - **强制安全边界**：所有写操作均须通过工作区路径校验与敏感文件名（`.env`、私钥等）校验，并进入用户审批卡片展示**红绿行级 Diff 预览**（支持一键在内置编辑器展开完整对比）；批准写入前在会话内存/临时快照记录原始字节，提供一键「撤回本次修改」能力。
- **FR-22：AI 会话按工作区持久化与自动上下文摘要**
  - 将各 Workspace 的对话历史与工具执行摘要脱敏保存至 `%APPDATA%\wmux\ai_sessions/<workspace_id>.json`（原子写入，自动剔除任何 API Key 字符串），应用重启后自动按工作区懒加载恢复。
  - 当对话轮次或估算字节数达到上下文预算上限时，自动将早期对话压缩为结构化 `[任务背景摘要]`，保留最近若干轮完整消息与未决工具调用对，避免硬滑窗截断丢失初始需求约束。
- **FR-23：多模型预设一键切换与多协议兼容**
  - `config.toml` 支持配置多组命名模型预设（`[[ai.profiles]]`），AI 侧边栏顶栏提供快速下拉切换器。
  - 在原生 `winhttp.dll` 传输层之上支持三类协议格式：`openai_compatible`（默认）、`anthropic_messages`（Claude 原生流式与 Tool Use）、`gemini`（Google Gemini 原生流式与 Function Calling）。
- **FR-24：本地 MCP（Model Context Protocol）客户端支持**
  - 支持在 `config.toml` 的 `[[ai.mcp_servers]]` 声明本地 Stdio MCP Server（启动命令、参数与环境变量，Windows 下默认 `CREATE_NO_WINDOW`），会话按需拉起并经 JSON-RPC 2.0 获取 `tools/list`，将外部工具合并注入模型可用工具集，调用统一受审批与 30 秒超时保护约束。
- **FR-25：CMD 与 WSL 免侵入 Shell Integration 全覆盖**
  - 为 `cmd.exe` 与检测到的 WSL 发行版（`bash` / `zsh`）自动注入免修改用户宿主配置文件的 `OSC 7`（CWD）与 `OSC 133;D;<exit_code>`（命令结束与退出码）上报，使 `run_command` 与 `💡` 异常诊断在四大类终端中具备一致的精确退出码感知。

### 2.4 Phase 4：多 Coding Agent 协同壁垒（对应 Issue #9）

- **FR-26：`.wmux.toml` 声明式项目环境编排**
  - 支持解析项目根目录下的 `.wmux.toml`（声明分屏树轴向/比例、各 Pane 标题、相对工作目录、可选 Shell Profile 与 `startup_command`）。
  - 提供 CLI `wmux up [dir]` 及打开目录时的自动识别提示；**安全信任门禁**：首次对未授权路径执行 `startup_command` 前必须展示命令清单由用户点击「信任并启动」，信任记录按规范化路径 + 文件 SHA-256 存入 `%APPDATA%\wmux\trusted_projects.json`（文件变更后重新确认）。
- **FR-27：Git Worktree 一键并行工作区**
  - 新建 Workspace 弹窗与 CLI `wmux workspace new --worktree <branch>` 支持基于当前 Git 仓库自动创建新分支与独立 Worktree 目录并打开终端。
  - 关闭关联 Worktree 的 Workspace 时自动检查 `git status --porcelain`：若工作树干净可一键执行 `git worktree remove` 清理；若存在未提交改动则明确告警并默认仅关闭终端保留目录。
- **FR-28：全局 Agent 态势看板（Mission Control，`Ctrl+Shift+M`）**
  - 窗口顶栏实时显示全局待关注分屏计数徽标（统计 `WaitingInput`、`Error`、`Completed+Unread`）；打开 Mission Control 浮层可跨全部顶部 Tab 与后台 Workspace 浏览待处理分屏卡片（含所属 Tab/Workspace、状态徽标、耗时与末尾 3 行输出预览），点击或回车一步跨 Tab 跳转聚焦。

### 2.5 Phase 5：内置编辑器完善与安装分发（对应 Issue #10）

- **FR-29：内置 `CodeEditor` 选区、撤销栈与大文件渲染**
  - 支持鼠标点击定位、鼠标拖拽框选、`Shift+方向键` 扩选、`Ctrl+A/C/X/V` 选区剪贴板读写，以及有界多步撤销/重做栈（`Ctrl+Z` / `Ctrl+Y`）。
  - 仅对当前视口可见行区间构建 GPUI 渲染节点（支撑万行级文件流畅滚动），补充 YAML、PowerShell、Bash、SQL、CSS/HTML 语法高亮规则。
- **FR-30：用户级 `PATH` 一键配置与自动化发布体系**
  - 提供 `wmux setup-path [--uninstall]` 与 GUI 说明页一键按钮，幂等更新 `HKCU\Environment\Path` 并广播环境变量变更通知。
  - 提供 `scripts/install.ps1`、`scoop` / `winget` 包描述模板及 `.github/workflows/release.yml` 自动化构建、静态依赖校验与 GitHub Release 发布流水线。

---

## 3. 非功能需求（NFR）与不做什么（Non-Goals）

- **零外部 DLL 铁律**：所有新增能力（二进制帧、正则搜索、文件热重载、Diff 计算、多模型 SSE、MCP Stdio）均不得引入动态链接 VC++ 运行库、OpenSSL DLL 或 WebView2。
- **高吞吐流畅度**：单 Pane 每秒输出 50,000 行文本时，GUI 主线程帧耗时保持稳定，键盘与窗口交互无冻结。
- **非目标（Non-Goals）**：
  - 内置 `CodeEditor` 定位为轻量配置/补丁审阅编辑器，不引入 LSP 语言服务器或完整 IDE 插件体系；
  - 不内置重型图形化 Git 客户端或远程 SFTP 文件传输管理器。

---

## 4. 阶段验收标准汇总（Acceptance Criteria）

- **AC-6（Issue #6）**：拆分后单文件职责清晰；`PROTOCOL_VERSION` 升级后旧守护进程平滑热重启；高频刷屏压测无丢尾、无 UI 卡死。
- **AC-7（Issue #7）**：`Ctrl+Shift+F` 可跨历史行精确高亮跳转；`Ctrl+Shift+P` 全键盘流秒切工作区与动作；拖拽排序持久化生效；广播输入带显著边框提示；改 `config.toml` 保存即刻热生效。
- **AC-8（Issue #8）**：AI `edit_file` / `write_file` 展示准确红绿 Diff、经确认落盘并可一键撤回；重启窗口恢复各工作区历史对话；侧边栏可切换多模型并调用本地 MCP 工具；PowerShell / Git Bash / CMD / WSL 四环境均能精准捕获 `run_command` 退出码。
- **AC-9（Issue #9）**：`.wmux.toml` 经哈希信任确认后一键拉起完整分屏与服务；Git Worktree 新建与脏状态保护闭环；Mission Control 准确跨顶部 Tab 聚合待处理 Agent 并一键直达。
- **AC-10（Issue #10）**：`CodeEditor` 选区剪贴板与多步撤销重做正常且保留原文件 CRLF/LF；`wmux setup-path` 幂等安全；`package.ps1` 产出零外部依赖便携包并通过 `dumpbin` 校验。
