# `wmux`

Windows 原生 GPU 渲染（Rust + GPUI / DirectX）的 AI Agent / 多项目并行终端工作台，内置真 `tmux` 级独立后台守护进程（`wmuxd.exe`）。

## 核心特性
- **真后台会话持久化**：独立 `wmuxd.exe` 守护进程托管全部 ConPTY 会话与服务端终端状态机（`alacritty_terminal`）；关闭 GUI 窗口后彻底退出 `wmux.exe`（零显存/GUI 内存占用），重新打开瞬间无损恢复所有屏幕内容与滚动历史。
- **三层工作区管理（1:1 映射 tmux）**：左侧 Workspace 侧边栏（Session）→ 顶部 Tab 栏（Window）→ 自由水平/垂直二叉树分屏（Pane），支持鼠标拖拽调比例与 Pane Zoom 缩放。
- **跨重启惰性恢复**：自动落盘工作区骨架快照至 `%APPDATA%\wmux\snapshot.json`，电脑重启后按需惰性唤醒各 Workspace 的 Shell。
- **AI Agent 状态感知与通知**：自动解析 `OSC 7/9/99/777/133` 与 `BEL`，并提供 `wmux status` / `wmux notify` 供 Claude Code / Codex / Gemini CLI Hooks 上报状态与触发 Windows Toast 系统通知（点击通知直达目标 Pane）。
- **语义 CLI + `tmux` 子命令兼容**：支持 `--json` 输出以及常用 `tmux` 子命令（`new-session`、`split-window`、`send-keys`、`capture-pane`、`list-panes` 等）。
- **零运行时依赖分发**：Release 构建静态链接 CRT，最终用户仅需 `wmux.exe` 与 `wmuxd.exe` 即可直接运行，无需安装 Rust、VC++ Redistributable、Node.js 或 WebView2。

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
| 打开/关闭使用与快捷键说明 | `Ctrl+Shift+H`（或标题栏 `? 说明`） | `Prefix` → `?` |
| 切换相邻 Pane 焦点 | `Alt + 方向键` | `Prefix` → 方向键 |
| 切换 Workspace | `Alt + 1..9` | `Prefix` → `1..9` |
| 复制 / 粘贴 | `Ctrl+Shift+C` / `Ctrl+Shift+V`（或右键粘贴） | — |

## 常用 CLI 示例

```powershell
# 启动桌面端
wmux

# 查看所有工作区（JSON 格式，方便脚本与 AI Agent 编排）
wmux --json workspace list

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
