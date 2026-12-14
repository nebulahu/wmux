# `wmux`

Windows 原生 GPU 渲染（Rust + GPUI / DirectX）的 AI Agent / 多项目并行终端工作台，**单文件 `wmux.exe`** 内置真 `tmux` 级后台会话守护服务（无需独立的 `wmuxd.exe`）。

## 核心特性
- **干净彻底退出与骨架快照恢复**：默认关闭窗口（`×` / `Alt+F4`）时自动落盘工作区与路径快照至 `%APPDATA%\wmux\snapshot.json`，并同步终止内置后台会话守护进程及全部子 Shell / 孙进程树（零残留后台进程；如需关窗保活可在 `config.toml` 开启 `keep_daemon_on_close = true`）。
- **独立多标签 + 三层工作区隔离**：顶部独立 Tab 栏（每个 Tab 拥有专属隔离的左侧 Workspace 列表）→ 自由水平/垂直二叉树分屏（Pane），支持鼠标拖拽调比例与 Pane Zoom 缩放。
- **多 Pane 工作台 AI 智能体**：右侧独立可调宽 AI 侧边栏（`Ctrl+Shift+I` 或顶栏 `✦ AI`），支持 SSE 流式输出、按工作区持久化隔离的多轮对话（脱敏落盘至 `%APPDATA%\wmux\ai_sessions\` + 关键证据保留式历史压缩）、真实 PTY 命令执行结果回传闭环（ReAct）以及 14 个原生工具调用（只读浏览目录/代码/Git/Blocks 且支持批量并发执行、**受控 `edit_file` / `write_file` 行级红绿 Diff 预览审批与一键撤回**、跨分屏读取日志与停止/重启进程审批并带执行前状态新鲜度校验、自动新建分屏编排前后端联调、定位打开内置编辑器），配合 `💡` 终端报错自动感知一键诊断；原生支持 OpenAI 兼容（百炼通义千问 Qwen / DeepSeek / OpenAI / 本地 Ollama）、**Anthropic Messages API（Claude）**与 **Google Gemini** 多模型配置快速切换，以及**本地 Stdio MCP（JSON-RPC 2.0）工具自动发现与审批调用**。
- **多 Coding Agent 并行编排壁垒（v0.6.0）**：
  - **`.wmux.toml` 声明式项目环境编排**：支持递归分屏树 `[layout]` 与简洁 `[[panes]]` 语法一键拉起完整多 Pane 工作区（`wmux up [dir]` 或侧边栏「⚡ 检测到 `.wmux.toml` · 一键编排」），内置按规范化路径 + **SHA-256 哈希**绑定的安全信任门禁（`%APPDATA%\wmux\trusted_projects.json`），首次执行或文件变更后强制确认 `startup_command`。
  - **Git Worktree 一键并行工作区**：新建工作区弹窗及 `wmux workspace new --worktree <branch>` 一键在同级 `<repo>-wt/<branch>` 创建隔离并行工作树；关闭关联 Worktree 的工作区时自动检测 `git status --porcelain`，干净工作树支持一键 `git worktree remove` 清理，脏工作树醒目告警并默认仅关闭终端保护未提交代码。
  - **全局 Agent 态势看板（Mission Control，`Ctrl+Shift+M`）**：顶栏实时显示跨全部顶部 Tab 的待关注分屏计数徽标（`WaitingInput` / 待审批 AI / `Error` / `Completed+Unread`），浮层卡片按紧急度排序并展示所属 Tab/工作区、状态耗时与末尾 3 行输出预览，点击或回车一步跨 Tab 直达聚焦。
- **全 Shell 非侵入式深度集成**：自动注入 PowerShell 7 / Windows PowerShell / Git Bash / **CMD（`OSC 9;9` 实时路径 + AI 命令退出码精确捕获，不开启 `/V:ON` 保留 `!` 字符）** / **WSL（`WSLENV` + `PROMPT_COMMAND` 透传 `OSC 7` 与 `OSC 133`）**。
- **Windows 资源管理器右键直达合并**：支持免管理员权限一键注册文件夹/磁盘右键菜单（`在此处打开 wmux`），触发后自动在目标目录创建新 Tab + Workspace 并合并置顶至现有单窗口。
- **现代交互细节与高效调度**：支持终端内增量搜索（`Ctrl+Shift+F`，跨 10,000 行历史回滚、大小写/正则高亮跳转）、全局命令面板（`Ctrl+Shift+P`，模糊秒切 Tab/Workspace/Shell/主题）、Tab 与 Workspace 拖拽重排、多 Pane 广播输入（`Ctrl+Alt+B`）、5 套内置深浅色主题与 `config.toml` 保存热重载；拖选文本自动弹出悬浮「复制 / 打开链接 / 问 AI」操作条，自动识别终端内 `http(s)://` 链接悬停高亮并单击跳转默认浏览器，内置轻量代码编辑器（支持 `vi` / `vim` 直调）。
- **高性能增量渲染与传输**：`wmuxd` 侧采用 10ms 帧合并与脏行紧凑二进制增量同步（协议 v4，升级自动热重启旧版守护进程），Box-Drawing 线框像素级几何自绘与跨 DPI 平滑对齐。
- **跨重启惰性恢复**：自动落盘工作区骨架快照至 `%APPDATA%\wmux\snapshot.json`，电脑重启后按需惰性唤醒各 Workspace 的 Shell。
- **AI Agent 状态感知与通知**：自动解析 `OSC 7/9/99/777/133` 与 `BEL`，并提供 `wmux status` / `wmux notify` 供 Claude Code / Codex / Gemini CLI Hooks 上报状态与触发 Windows Toast 系统通知（点击通知直达目标 Pane）。
- **语义 CLI + `tmux` 子命令兼容**：支持 `--json` 输出以及常用 `tmux` 子命令（`new-session`、`split-window`、`send-keys`、`capture-pane`、`list-panes` 等）。
- **Warp 式命令/进程块与轻量进程管控（v0.8.0）**：
  - **独立 Block 卡片流 + 底部原生 PTY 输入区**：新建分屏默认启用独立 Block 卡片流（支持 `Ctrl+Shift+K` 或 Pane 顶栏「⊞ Blocks / ≡ 经典」瞬时切换），每条命令与输出封装为带状态色条、退出码与耗时的独立卡片，底部继续保留原生 Shell 实时输入（PowerShell PSReadLine、Bash/WSL Tab 补全与交互式确认 100% 兼容）；检测到 `vim` / `htop` 等 `ALT_SCREEN` 全屏 TUI 自动无缝切全屏画布并在退出后沉淀运行摘要块。
  - **长输出阅读与单块高频操作**：滚动长块时支持**卡片头吸顶（Sticky Header）**，超过 200 行自动折叠尾行并提供「展开全部 / 仅看报错 / 块内关键字筛选」；单块支持「复制命令 / 复制输出 / 重跑 / 问 AI（失败块一键诊断报错）/ 折叠 / 删除」及 `Ctrl+↑/↓` 键盘跨块导航。
  - **Windows 子进程树洞察与生命周期控制**：基于原生 Win32 API（零外部依赖）对运行超过 2 秒的进程后台异步探测主进程名、PID、TCP 监听本地端口（如 `:3000 ↗` 点击直达浏览器）与工作集内存，提供「优雅停止 `Ctrl+C` / 强杀子进程树（保留 Shell 存活）/ 一键重启」，并同步汇总到左侧工作区栏与 `Ctrl+Shift+M` 进程总控台。
- **内置轻量代码编辑器升级（v0.7.0）**：支持鼠标点击精确定位（含宽字符对齐）、鼠标拖拽/双击选词/三击选行与 `Shift+方向键` 扩选、`Ctrl+A/C/X/V` 选区剪贴板读写、有界多步撤销与重做（`Ctrl+Z` / `Ctrl+Y` / `Ctrl+Shift+Z`）、保存严格保留原文件 `CRLF/LF` 与末尾换行、按可视窗口虚拟化渲染加滚动条指示，并扩展 YAML、PowerShell/Bash、SQL、HTML/CSS 语法着色。
- **零运行时依赖单文件分发与自动化安装体系**：Release 构建静态链接 CRT，最终用户仅需**单个 `wmux.exe`** 即可直接运行（内置 CLI / GUI / 后台会话守护，`package.ps1` 自动执行 `dumpbin` 零外部 DLL 严格门禁并生成 `.sha256` 校验文件），配套提供一键安装脚本（`scripts/install.ps1`）、免 UAC 用户级 PATH 配置（`wmux setup-path`）、可选非打扰式 GitHub Release 新版本提示、`scoop` / `winget` 清单模板及 GitHub Actions 自动发布流水线。

## 快速安装（Windows x64）

```powershell
# 一键下载最新版、校验 SHA-256、解压至 %LOCALAPPDATA%\wmux 并自动配置用户 PATH（免管理员权限）
irm https://raw.githubusercontent.com/nebulahu/wmux/main/scripts/install.ps1 | iex

# 检查并一键原地自更新（强制校验 SHA-256，也可在 GUI 顶栏点击「↑ 升级 vX.Y.Z」）
wmux update
wmux update --check

# 手动配置 / 移除当前目录到用户级 PATH（HKCU\Environment\Path）
wmux setup-path
wmux setup-path --uninstall
```

包管理器清单模板位于 [packaging/scoop/wmux.json](packaging/scoop/wmux.json) 与 [packaging/winget/](packaging/winget/)。

## 默认快捷键（可在 `%APPDATA%\wmux\config.toml` 自定义）

| 功能 | 默认快捷键（类 Mac） | 可选 tmux 前缀模式（`tmux_prefix = "ctrl-b"`） |
| --- | --- | --- |
| 向右分屏 | `Ctrl+Shift+D` | `Prefix` → `%` |
| 向下分屏 | `Ctrl+Shift+E` | `Prefix` → `"` |
| 新建 Tab | `Ctrl+Shift+T` | `Prefix` → `c` |
| 新建 Workspace | `Ctrl+Shift+N` | — |
| 关闭当前 Pane | `Ctrl+Shift+W` | `Prefix` → `x` |
| Pane 缩放（Zoom） | `Ctrl+Shift+Z` | `Prefix` → `z` |
| 折叠/展开侧边栏 | `Ctrl+Shift+B` | — |
| 打开/聚焦右侧 AI 智能体 | `Ctrl+Shift+I`（或顶栏 `✦ AI`） | — |
| 终端内增量搜索（含 10,000 行历史） | `Ctrl+Shift+F` | `Prefix` → `/` |
| 全局命令面板（工作区/动作/Shell/主题） | `Ctrl+Shift+P` | `Prefix` → `:` |
| 全局进程与 Agent 总控台（Mission Control） | `Ctrl+Shift+M`（或顶栏 `🔔 待关注` / `◎ 态势`） | — |
| 切换当前分屏视图模式（Blocks / 经典流） | `Ctrl+Shift+K`（或分屏顶栏 `⊞ Blocks`） | — |
| 跨 Block 卡片上下导航选中 | `Ctrl+↑` / `Ctrl+↓`（选中后 `Space` 折叠、`c` 复制、`r` 重跑、`i` 问 AI、`Esc` 回输入区） | — |
| 切换多 Pane 广播输入 | `Ctrl+Alt+B` | — |
| 打开/关闭使用与快捷键说明 | `Ctrl+Shift+H`（或标题栏 `? 说明`） | `Prefix` → `?` |
| 切换相邻 Pane 焦点 | `Alt + 方向键` | `Prefix` → 方向键 |
| 切换当前 Tab 内 Workspace | `Alt + 1..9` | `Prefix` → `1..9` |
| 复制 / 粘贴 | `Ctrl+Shift+C`（或选区悬浮复制） / `Ctrl+Shift+V`（或右键菜单） | — |

## 常用 CLI 示例

```powershell
# 启动桌面端
wmux

# 查看所有工作区（JSON 格式，方便脚本与 AI Agent 编排）
wmux --json workspace list

# 在指定目录打开并合并到现有 wmux 窗口（新增独立 Tab + Workspace）
wmux open .

# 按项目根目录 .wmux.toml 一键编排完整分屏环境（首次需 --trust 确认或 --no-run 仅建骨架）
wmux up . --trust

# 一键创建/清理并行 Git Worktree 工作区
wmux workspace new --worktree feat/auth-refactor
wmux workspace close <workspace_id> --remove-worktree

# 配置 / 移除用户级 PATH（免 UAC，自动广播环境变量变更）
wmux setup-path
wmux setup-path --status
wmux setup-path --uninstall

# 注册 / 移除 Windows 资源管理器右键菜单（当前用户免 UAC）
wmux context-menu install
wmux context-menu uninstall

# 在 AI Agent Hook 中上报状态与发送系统通知（自动读取 $WMUX_PANE_ID）
wmux status --state waiting --message "等待审批文件修改"
wmux notify --title "Claude Code" --body "重构完成，请验收" --state completed

# tmux 兼容子命令
wmux tmux new-session -s backend -c E:\repo
wmux tmux split-window -h
wmux tmux send-keys "cargo test" Enter
wmux tmux capture-pane -p -S -50

# 查看/停止后台守护进程
wmux daemon status
wmux daemon stop
```

## 构建与打包（仅开发机需要 Rust + VS C++ Build Tools + CMake）

```powershell
cargo test --workspace
.\scripts\package.ps1
```
