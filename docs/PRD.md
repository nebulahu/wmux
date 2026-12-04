# `wmux` 产品需求文档（PRD）

> **版本**：v0.3  
> **目标平台**：Windows 10 (1903+) / Windows 11 (x64)  
> **定位**：Windows 原生 GPU 渲染的 AI Agent / 多项目并行终端工作台，内置真 `tmux` 级后台会话持久化引擎与多 Pane 工作台 AI 智能体。  
> **增量规格**：
> - [v0.2 增量需求规格说明书（Issues #4、#5）](./issues-20261201-PRD.md)
> - [v0.4–v0.6 增量产品需求文档（Issues #6 ~ #10）](./issues-20261203-PRD.md)

---

## 1. 背景与目标

### 1.1 核心痛点
1. **Windows 缺少原生 `tmux`**：macOS/Linux 开发者习惯用 `tmux` 实现关窗口不杀进程、多会话/分屏管理与脚本化编排；Windows 下依赖 WSL 跑 `tmux` 无法直接托管原生 PowerShell / CMD / Git Bash 进程，且路径与工具链割裂。
2. **多 AI Coding Agent 并行管理困难**：同时在多个仓库/分支运行 Claude Code、Codex、Gemini CLI 或 Dev Server 时，传统多标签终端缺少项目级侧边栏、Git 状态感知与“等待审批 / 任务完成”的即时提醒（类似 macOS 上的 `cmux`）。
3. **Web 壳终端开销大**：基于 Electron 的终端工具常驻内存与显存较高，关闭窗口后若要保活进程往往只能整套浏览器内核驻留后台。

### 1.2 产品目标
打造一款纯 Rust 编写、DirectX GPU 原生渲染的桌面终端工作台 **`wmux`**：
- **真后台持久**：独立守护进程 `wmuxd.exe` 托管全部 ConPTY 会话与终端屏幕状态；关闭 GUI 窗口即彻底释放 GUI 进程与显存，后台任务 100% 不中断。
- **macOS / `cmux` 级工作流**：左侧 Workspace 侧边栏 + 顶部 Tab + 自由二叉树分屏 + AI Agent 状态徽标与 Windows 系统通知。
- **零运行时依赖分发**：最终打包产物为原生 Windows 可执行文件（`wmux.exe` / `wmuxd.exe`），终端用户开箱即用，无需安装 Rust、VS Build Tools、Node.js 或 WebView2。

---

## 2. 领域术语表（Domain Glossary）

以下术语为产品、代码接口与测试用例的统一词汇：

| 术语 | 映射 tmux 概念 | 定义 |
| --- | --- | --- |
| **Daemon (`wmuxd`)** | `tmux server` | 独立后台守护进程，负责 ConPTY 托管、服务端终端状态机、IPC 服务、通知派发与快照落盘。 |
| **Client (`wmux`)** | `tmux client` | GUI 桌面窗口或 CLI 命令行客户端，通过 Windows Named Pipe 连接 Daemon。 |
| **Workspace** | `Session` | 左侧边栏的顶层项目/会话单元，关联名称、当前目录、Git 状态与未读/Agent 状态。 |
| **Tab** | `Window` | Workspace 内部的顶部标签页，持有一棵分屏布局树（`SplitTree`）。 |
| **Pane** | `Pane` | 终端分屏叶子节点，绑定一个逻辑终端实例（可处于活跃或冷快照未唤醒状态）。 |
| **AgentStatus** | — | Pane/Workspace 的任务状态枚举：`Idle`、`Running`、`WaitingInput`、`Completed`、`Error`。 |
| **WorkspaceSnapshot** | `tmux-resurrect` 快照 | 落盘的 Workspace/Tab/SplitTree 骨架、Shell Profile 与工作目录，用于跨系统重启的惰性恢复。 |

---

## 3. 核心功能需求（v0.1 日用版）

### FR-1：独立 Daemon 与无损重连
- **描述**：`wmuxd.exe` 在首次启动 `wmux`（GUI 或 CLI）时若未运行则自动拉起，常驻后台并通过 `\\.\pipe\wmux-<user>` 提供服务。
- **服务端终端状态机**：每个活跃 Pane 在 Daemon 内部维护完整的 `alacritty_terminal` 网格、属性、光标与滚动历史（默认 10,000 行）。
- **关闭与清理（默认彻底关闭全部后台进程）**：
  - 点击 GUI 关闭按钮（或 `Alt+F4` / 任务栏关闭）时，自动保存工作区骨架快照 `snapshot.json`，随后同步终止 `wmuxd.exe` 及所有子 Shell 与孙进程树（配合 Windows Job Object `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 内核级兜底，确保无任何残留后台进程）。
  - 若高级用户在 `config.toml` 显式配置 `keep_daemon_on_close = true`，则保留关窗口后台保活与重连能力。
- **验收标准**：
  - 在 Pane 中运行持续输出命令（如循环打印时间戳），关闭 GUI 窗口并确认任务管理器中无 `wmux.exe` 进程；等待 5 秒后重新打开 `wmux.exe`，可见该进程仍在运行且关闭期间的输出完整保留。

### FR-2：三层工作区管理与自由分屏
- **Workspace 侧边栏**：支持新建、重命名、关闭、快捷键切换（`Alt+1..9`）、折叠/展开侧边栏。
- **顶部 Tab 栏**：每个 Workspace 内支持多 Tab 新建、重命名、关闭与切换。
- **二叉树自由分屏**：
  - 支持将当前 Pane 水平拆分（右侧）或垂直拆分（下方），支持无限嵌套拆分。
  - 支持鼠标拖拽分割线实时调整比例，支持快捷键在相邻 Pane 间移动焦点。
  - 支持 **Pane Zoom**（临时最大化当前 Pane，再次触发恢复原分屏布局，对标 `tmux Prefix+z`）。

### FR-3：跨重启骨架快照与惰性唤醒
- **自动落盘**：当 Workspace/Tab/SplitTree 结构或 Pane 工作目录变化时，防抖写入 `%APPDATA%\wmux\snapshot.json`（原子写入防损坏）。
- **惰性唤醒**：电脑重启或手动重启 Daemon 后重新打开 `wmux`，自动还原全部 Workspace 侧边栏与 Tab/分屏骨架；仅立即拉起当前激活 Workspace 的 Shell，其余 Workspace 保持“待唤醒”状态，首次切换进入时再按记录的 Shell Profile 与 CWD 拉起进程。

### FR-4：Shell 自动探测与 Profile
- **自动探测**：启动时自动识别本机可用的 PowerShell 7 (`pwsh.exe`)、Windows PowerShell (`powershell.exe`)、Git Bash (`bash.exe`)、CMD (`cmd.exe`) 以及已安装的 WSL 发行版（`wsl.exe -l -q`）。
- **默认与自定义**：默认优先使用 PowerShell（若装有 `pwsh` 则优先 `pwsh`，否则 `powershell.exe`），用户可在 `config.toml` 指定默认 Shell 或添加自定义 Profile。
- **远程连接**：v1 不内置 SSH 主机管理器，直接在本地 Shell 中使用系统 OpenSSH。

### FR-5：AI Agent 状态感知与通知系统（双轨）
- **协议零配置感知（Daemon 侧解析）**：`OSC 7`（CWD）、`OSC 9` / `OSC 99` / `OSC 777` + `BEL (\x07)`（通知与未读）、`OSC 133`（命令起止标记）。
- **CLI / Hook 精确上报**：`wmux status` / `wmux notify`，子进程自动注入 `WMUX_PANE_ID`、`WMUX_WORKSPACE_ID`、`WMUX_TAB_ID`、`WMUX_PIPE`。
- **视觉反馈与系统通知**：侧边栏状态徽标与未读高亮；目标 Pane 非聚焦或 GUI 关闭时由 `wmuxd` 发送 Windows Toast 通知，点击通知拉起/置顶 `wmux.exe` 并定位目标 Pane。

### FR-6：Git 与 CWD 实时感知
- 侧边栏 Workspace 卡片显示活跃 Pane 简短目录名、Git 分支名与脏状态标记（后台异步限流采集）。

### FR-7：配套 CLI 与常用 `tmux` 子命令兼容
- **现代语义 CLI（支持 `--json`）**：`workspace`、`tab`、`pane`、`send`、`capture`、`status`、`notify`、`daemon`。
- **常用 `tmux` 子命令兼容层**：`new-session`、`list-sessions`、`kill-session`、`new-window`、`split-window (-h / -v)`、`list-panes`、`send-keys`、`capture-pane -p`、`kill-pane`。

### FR-8：交互、快捷键与现代终端基础体验
- **快捷键双轨配置（`%APPDATA%\wmux\config.toml`）**：默认类 Mac 直达快捷键（`Ctrl+Shift` / `Alt`）+ 可选 `tmux_prefix` 前缀键模式（`ctrl-b` / `ctrl-a`），全量可自定义。
- **GPU 终端渲染与输入**：DirectWrite 字体渲染 + 中文字体回退 + 24-bit TrueColor + Windows 中文 IME + 选区复制粘贴 + 滚动回看。

### FR-9：多行输入稳定性与守护进程协议自愈（v0.2）
- 守护进程协议版本握手（`PROTOCOL_VERSION`），升级后自动平滑热重启旧版 `wmuxd.exe`（先落盘快照再拉起新进程）。
- 新建 Tab / Workspace / 分屏透传客户端真实初始 `(cols, rows)`，消除首帧 ConPTY 二次重排导致的光标错位与底部残留提示符。
- 规范化多行粘贴（区分 `bracketed_paste` 与传统 Shell 换行符）及 `Shift+Enter` / `Alt+Enter` 多行按键编码，输入时自动归位滚动视口。

### FR-10：独立顶部 Tab 与侧边栏 Workspace 严格隔离（v0.2）
- 顶部 Tab 拥有完全独立的 `workspace_ids` 与 `active_workspace`，侧边栏展示与 `Alt+1..9` 严格限定于当前顶部 Tab，同目录新建自动追加序号区分。

### FR-11：终端选区点击复制与链接点击跳转（v0.2）
- 鼠标拖选文本后浮现“复制 / 打开链接 / 问 AI”操作条，并提供终端右键上下文菜单；自动识别 `http(s)://` 链接，悬停高亮下划线，单击调用默认浏览器安全打开。

### FR-12：Windows 资源管理器右键打开目录并合并到单窗口（v0.2）
- 支持 `HKCU` 免管理员注册/卸载文件夹与磁盘右键菜单（`wmux context-menu install/uninstall` 及 GUI 一键开关）；触发时在当前目录新增独立顶部 Tab + Workspace，自动合并进已打开的 `wmux` 窗口并置顶聚焦。

### FR-13：阿里云风格 AI 终端意图助手与报错诊断（v0.2）
- Pane 支持 `Shell` / `Agent` 双模式切换（`Ctrl+Shift+I`）与命令助手（`Ctrl+Shift+Y`）；支持自然语言意图生成命令并确认执行、`Shift+Enter` 强制 AI 解析、`💡` 终端报错自动感知与一键诊断，兼容任意 OpenAI 接口（百炼 Qwen / DeepSeek / OpenAI / Ollama）。

---

## 4. 非功能需求（NFR）

- **后台资源占用**：`wmuxd.exe` 空载常驻内存 < 25 MB；关闭 GUI 后 GPU 显存占用 = 0 MB。
- **渲染流畅度**：60+ FPS DirectX GPU 渲染。
- **零运行时依赖分发**：Release 静态链接 CRT（`+crt-static`），仅依赖 Windows 10/11 系统原生 API（含 `winhttp.dll` 原生 HTTPS）。
- **稳定性与安全性**：单个 Shell 异常退出或非法 ANSI 序列不影响 Daemon 与其他 Workspace；外部链接严格校验 `http/https` 协议，AI 密钥日志脱敏。

---

## 5. 版本路线图与非目标

- **v0.1**：FR-1 ~ FR-8。
- **v0.2**：FR-9 ~ FR-13（多行输入修复、Tab/Workspace 严格隔离、选区点击复制、URL 点击跳转、资源管理器右键打开目录合并单窗口、AI 终端助手与报错诊断、关窗进程树彻底清理）。
- **v0.3（当前版本）**：多 Pane 工作台 AI 智能体升级（统一右侧可调宽 AI 侧边栏、按工作区隔离多轮会话、SSE 流式输出、真实 ConPTY `OSC 133;D` 执行回传 ReAct 闭环、9 个本地只读与跨分屏编排工具、路径边界与白名单风险审批护栏）。
- **后续规划**：终端内搜索（`Ctrl+Shift+F`）、命令面板（`Ctrl+Shift+P`）、拖拽重排 Tab/Workspace、多主题热重载、广播输入。
- **非目标**：内置浏览器分屏、内置 SSH/SFTP 管理器、Windows 7/8 支持。
