# `wmux` 阶段性总结与后续升级路线图

> **记录日期**：2026-12-03  
> **当前基线**：`v0.3.0`（Commit `45dd60c`，IPC `PROTOCOL_VERSION = 3`）  
> **关联文档**：[产品需求文档（PRD.md）](./PRD.md) ｜ [v0.2 增量需求规格说明书](./issues-20261201-PRD.md)

---

## 一、当前项目全景总结（截至 v0.3.0）

### 1.1 产品定位与工程规模
`wmux` 是一款面向 Windows 10/11 原生打造的 **DirectX GPU 渲染（Rust + GPUI）多项目并行终端工作台与内置 AI 智能体中枢**，搭载真 `tmux` 级独立后台守护进程 `wmuxd.exe`。

- **代码规模**：Workspace 下辖 4 个核心 Crate（`wmux-protocol`、`wmux-daemon`、`wmux-cli`、`wmux-app`），共 **47 个 Rust 源码与集成测试文件、约 23,073 行代码**。
- **零运行时依赖分发**：Release 采用静态 CRT（`+crt-static`）构建，仅依赖 Windows 系统原生 API（DirectX / DirectWrite / ConPTY / Named Pipe / WinHTTP / WinRT Toast）。以 `dist/wmux-v0.3.0-windows-x64` 为基准，`wmux.exe` 约 **11.30 MB**，`wmuxd.exe` 约 **3.41 MB**，整包压缩产物仅 **5.56 MB**，开箱即用。

### 1.2 四层核心架构与已落地能力

| 模块 | 核心职责 | 当前已实现关键能力 |
| --- | --- | --- |
| **`wmux-protocol`** | 协议、布局与快照模型 | 长度前缀帧编解码（16 MiB 防护上限）、`PROTOCOL_VERSION = 3` 版本握手、无限嵌套二叉树分屏（`SplitTree` + 比例拖拽 + Zoom）、跨重启原子快照（`snapshot.json`）。 |
| **`wmux-daemon` (`wmuxd.exe`)** | 后台会话引擎与系统桥接 | Named Pipe 服务端、`portable-pty` ConPTY 会话托管、`alacritty_terminal` 服务端状态机（10,000 行回滚）、`OSC 7/9/99/777/133` 与 `BEL` 解析、PowerShell / Git Bash 自动 Prompt Hook（CWD 与命令退出码上报）、异步 Git 分支/脏状态探测、`vi`/`vim` 内置编辑器 Shim、Windows Job Object 内核级进程树清理兜底。 |
| **`wmux-cli`** | 命令行编排与系统集成 | 现代语义化 CLI（支持 `--json` 结构化输出）、常用 `tmux` 子命令兼容层（`new-session` / `split-window` / `send-keys` / `capture-pane` 等）、免 UAC 注册/卸载 Windows 资源管理器右键菜单（`HKCU`）、`wmux open` 单窗口合并唤醒。 |
| **`wmux-app` (`wmux.exe`)** | 原生 GPU 桌面端与 AI 智能体 | Win32 无边框融合标题栏、DirectWrite 等宽字体回退链与中文 IME 适配、**独立顶部 Tab ↔ 专属左侧 Workspace 严格隔离**、多行粘贴与初始 `(cols, rows)` 防重排错位、选区悬浮操作条（复制 / 打开链接 / 问 AI）、`http(s)://` 悬停高亮与点击跳转、内置轻量代码编辑器、右侧可调宽 **多 Pane AI 智能体侧边栏**。 |

### 1.3 版本演进里程碑（v0.1.0 → v0.3.0）
1. **v0.1.0（核心基座，`631cf9e`）**：打通 `wmux` ↔ `wmuxd` 守护进程分离架构、三层工作区与自由分屏、骨架快照惰性唤醒、AI Agent 状态徽标与 Windows Toast 通知、`tmux` 兼容 CLI。
2. **v0.2.0 ~ v0.2.1（桌面体验与生命周期闭环，`2801f5b` ~ `5453b2e`）**：
   - 完成独立顶层 Tab 隔离、内置代码编辑器、工作区弹窗与快捷键指南弹窗；
   - 修复多行输入光标错位，补齐守护进程跨版本无感热升级；
   - 落地资源管理器右键「在此处打开 wmux」单实例窗口合并置顶、选区复制条与 URL 跳转；
   - 收敛窗口关闭语义：默认关闭窗口自动落盘快照并递归终止 `wmuxd.exe` 及全部子/孙进程树（零后台残留），同时保留 `keep_daemon_on_close = true` 可选后台保活。
3. **v0.3.0（多 Pane 工作台 AI 智能体闭环，`45dd60c`）**：
   - 将早期单轮“意图转命令建议”升级为完整的 **多轮 ReAct 工作台智能体**：
     - **流式交互**：基于原生 `winhttp.dll` 实现零外部依赖的 SSE 流式对话、Reasoning 思考过程折叠展示、随时中断取消与自动降级兼容；
     - **9 大原生工作台工具**：只读感知（`list_directory`、`read_file`、`search_files`、`git_inspect`）、跨分屏协同（`list_panes`、`capture_pane`、`split_pane`）、真实 PTY 命令闭环（`run_command`，支持 `completion` 等待退出码与 `startup` 常驻服务启动观察双模式）以及编辑器联动（`open_editor`）；
     - **安全与信任边界**：工作区目录越界读取与敏感凭证文件（`.env`、私钥等）强制人工审批、Shell 命令三级风险评估（`Safe` / `Caution` / `Destructive`）、目标分屏忙碌占用检测（防止向运行中的服务或交互式 TUI 误注入命令）、单次自动执行步数上限保护。

---

## 二、后续升级方向分析（v0.4+）

结合当前代码架构、模块体量与产品差异化定位，后续升级建议围绕以下 **五大方向** 推进：

### 方向一：渲染与 IPC 传输性能深水区（架构减负与高吞吐流控）
- **现状瓶颈**：
  1. 当前 `ServerEvent::ScreenUpdated` 通过 Named Pipe 使用 JSON 全量序列化整屏 `TerminalScreen`（含全部单元格样式与字符）。在 `cargo build`、日志刷屏或多 Pane 并发输出场景下，JSON 编解码与内存分配开销偏高。
  2. 前端核心视图文件体量增长较快（`ui/app_view.rs` 约 4,346 行、`ui/ai_panel.rs` 约 2,324 行、`ai.rs` 约 1,853 行），状态耦合度上升。
- **升级路径**：
  1. **二进制 IPC + 脏行增量帧（Dirty-Row Delta）**：将高频屏幕更新升级为紧凑二进制协议，仅同步发生变化的网格行与光标状态；在 `wmuxd` 侧引入 8~16ms 帧合并与客户端消费背压（Backpressure），确保百万行刷屏下 UI 依然稳态 60+ FPS 且低 CPU 占用。
  2. **终端图形与字体细节打磨**：补齐 Box-Drawing / Powerline / Nerd Fonts 常用符号的像素级几何自绘（消除不同字号下的缝隙）、可选编程连字（Ligatures）以及跨不同缩放比例显示器拖拽时的字形缓存平滑重建。
  3. **UI 模块解耦拆分**：将 `app_view.rs` 与 `ai_panel.rs` 拆分为顶栏/侧边栏组件、分屏树容器、模态框路由、AI 会话状态机与工具执行器等独立子模块，降低后续功能叠加的心智负担。

### 方向二：终端高频效率能力补齐（主力终端日用闭环）
- **现状缺口**：日常高频检索、键盘流全局调度与多窗口批量操作尚待补齐。
- **升级路径**：
  1. **终端内增量搜索（`Ctrl+Shift+F`）**：支持在 Daemon 侧 10,000 行历史回滚缓冲区中进行关键字/大小写/正则搜索，画布实时高亮匹配项并支持 `Enter` / `Shift+Enter` 上下跳转定位。
  2. **全局命令面板（`Ctrl+Shift+P`）**：统一入口支持模糊搜索并秒切任意顶部 Tab / Workspace、快速指定 Shell Profile 新建分屏、一键触发内置动作与配置开关。
  3. **拖拽编排与多 Pane 广播输入（Broadcast Input）**：支持顶部 Tab 与左侧 Workspace 拖拽排序、分屏拖拽互换位置；支持将键盘输入同步广播至当前 Tab 下选中的多个 Pane，满足多服务/多节点同步操作场景。
  4. **主题系统与 `config.toml` 热重载**：监听配置文件变更即时刷新字体、字号、配色与快捷键；内置多套经典深浅色主题（Catppuccin、Tokyo Night、One Dark、GitHub Light 等）。

### 方向三：工作台 AI 智能体纵深进化（从“只读 + 跑命令”到“可控编码 + 开放生态”）
- **现状缺口**：
  1. 当前 9 个内置工具具备代码阅读与命令执行能力，但**缺少结构化文件修改工具与可视化 Diff 审阅**，AI 修改文件仍需绕道拼装 Shell 命令；
  2. AI 会话历史仅保存在 GUI 进程内存中，关闭窗口即清空；上下文达到 `MAX_CONVERSATION_TURNS` 时采用滑窗硬截断；
  3. 网络层仅支持 OpenAI Chat Completions 兼容格式，且未接入外部 MCP 工具生态；
  4. CMD 与 WSL 默认缺少 PowerShell / Git Bash 已具备的自动 `OSC 133` 命令结束信号注入。
- **升级路径**：
  1. **受控文件编辑工具（`edit_file` / `write_file`）+ 内联 Diff 审批**：允许 AI 提交精确行块补丁，在侧边栏或内置 `CodeEditor` 中直接展示红绿 Diff 预览，支持用户一键「应用修改 / 拒绝 / 单步回滚」。
  2. **AI 会话按工作区持久化与自动摘要压缩**：将对话记录脱敏落盘至 `%APPDATA%\wmux\ai_sessions\`，重开项目无缝续聊；长对话超限时自动将早期轮次压缩为结构化上下文摘要，避免丢失关键任务背景。
  3. **多模型快速切换与多协议兼容**：支持在 `config.toml` 配置多个模型预设并在侧边栏顶栏一键切换（例如轻量模型做日常命令生成、推理模型做复杂排障），原生适配 Anthropic Messages API 与 Gemini 接口。
  4. **MCP（Model Context Protocol）客户端接入**：支持挂载本地 Stdio / HTTP SSE MCP Server，让终端智能体按需接入数据库 Schema、知识库、Issue 追踪或浏览器调试能力。
  5. **全 Shell Integration 覆盖**：为 `cmd.exe` 与常见 WSL Shell（`bash` / `zsh` / `fish`）补齐免配置 `OSC 7 + OSC 133` 钩子注入，使 `run_command` 与 `💡` 报错感知在所有终端环境下均具备精确退出码。

### 方向四：多 Coding Agent 协同指挥中心（核心差异化壁垒）
- **战略定位**：`wmux` 相比普通终端（Windows Terminal）与传统重型 IDE 的最大差异化，在于**同时驾驭多个外部 CLI AI Agent（Claude Code、Codex、Gemini CLI）与本地微服务的并行编排体验**。
- **升级路径**：
  1. **Git Worktree 一键并行工作区**：新建 Workspace 时支持「基于新分支创建独立 Git Worktree 并自动拉起指定 Agent/Shell」，让同一仓库的多个需求或修复方案并行推进而互不干扰，合并后支持一键回收 Worktree。
  2. **全局 Agent 态势看板（Mission Control）**：提供跨 Tab / 跨 Workspace 的聚合视图与顶栏汇总徽标，集中列出所有处于 `WaitingInput`（等待人工确认）、`Error`（构建/测试报错）和 `Completed`（任务就绪待验收）的终端分屏，点击直达对应现场。
  3. **项目级环境编排文件（`.wmux.toml`）**：支持在代码仓库根目录声明分屏布局、各 Pane 初始目录与启动命令（如一键拉起前端 + 后端 + 数据库日志 + AI Agent 四分屏），团队共享开箱即用的开发环境拓扑。

### 方向五：内置编辑器完善与工程分发体系
- **内置轻量代码编辑器升级**：补齐鼠标拖选文本与剪贴板联动、多步撤销/重做栈（`Ctrl+Z` / `Ctrl+Y`）、大文件按需分块渲染以及常见配置文件（TOML / JSON / YAML / PowerShell / Rust / TS）更精细的语法着色。
- **安装分发与升级体验**：补充标准化安装脚本 / `winget` / `scoop` 包描述清单，支持一键配置用户级 `PATH` 环境变量与版本更新检查提示。

---

## 三、推荐分阶段落地优先级与关联 Issues

| 阶段 | 关联 GitHub Issue | 目标定位 | 核心交付项 |
| --- | --- | --- | --- |
| **Phase 1（v0.4 基座）** | [Issue #6](https://github.com/nebulahu/wmux/issues/6) | 架构减负与 IPC 性能基座 | 1. 拆分 `app_view.rs` 与 `ai_panel.rs` 模块结构；<br>2. IPC 屏幕更新脏行增量与紧凑二进制帧；<br>3. `wmuxd` 8~16ms 帧合并与背压流控；<br>4. Box-Drawing 几何自绘与跨 DPI 平滑重建。 |
| **Phase 2（v0.4 效率）** | [Issue #7](https://github.com/nebulahu/wmux/issues/7) | 补齐主力终端高频短板 | 1. 终端内增量搜索（`Ctrl+Shift+F`）；<br>2. 全局命令面板（`Ctrl+Shift+P`）；<br>3. Tab/Workspace 拖拽重排与多 Pane 广播输入；<br>4. 多主题切换与 `config.toml` 热重载。 |
| **Phase 3（v0.5 AI 进化）** | [Issue #8](https://github.com/nebulahu/wmux/issues/8) | 打通“读—改—跑—验—续”闭环 | 1. 受控 `edit_file`/`write_file` 工具与内联 Diff 审批回滚；<br>2. AI 会话按工作区持久化与自动上下文摘要；<br>3. 多模型一键切换、Claude/Gemini 原生协议与 MCP 客户端；<br>4. CMD / WSL 免侵入 `OSC 7 + OSC 133` 全覆盖。 |
| **Phase 4（v0.6 护城河）** | [Issue #9](https://github.com/nebulahu/wmux/issues/9) | 打造多 Agent 并行指挥台 | 1. `.wmux.toml` 声明式项目分屏与启动编排（含信任确认）；<br>2. Git Worktree 一键并行工作区与回收；<br>3. 跨 Tab 全局 Agent 态势看板（Mission Control）。 |
| **Phase 5（编辑器与分发）** | [Issue #10](https://github.com/nebulahu/wmux/issues/10) | 完善编辑体验与分发链路 | 1. 内置 `CodeEditor` 鼠标拖选、多步撤销重做与大文件虚拟渲染；<br>2. 一键配置用户级 `PATH` 与更新提示；<br>3. 安装脚本、`scoop`/`winget` 清单与 CI 自动发布流水线。 |
