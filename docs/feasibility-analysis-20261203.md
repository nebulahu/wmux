# `wmux` v0.4–v0.6 技术可行性与风险评估报告

> **评估日期**：2026-12-03  
> **对应需求**：[v0.4–v0.6 增量产品需求文档（Issues #6 ~ #10）](./issues-20261203-PRD.md)  
> **技术栈约束**：Rust 2024、`gpui = 0.2.2`、`alacritty_terminal = 0.26`、`portable-pty = 0.9`、Windows 10/11 x64、`+crt-static` 零外部运行时 DLL

---

## 1. 总体可行性结论

**总体结论：高度可行（Green / 可直接进入工程实施）**。  
经核查当前仓库源码、`Cargo.lock` 依赖树与 Windows 系统原生 API 边界，Issues `#6` ~ `#10` 规划的全部功能均可在 **不破坏 `+crt-static` 零外部运行时依赖、不引入重型 C/C++ 外部库** 的前提下，基于现有 4-Crate 架构平滑演进落地。

---

## 2. 核心技术点逐项可行性与方案选型

### 2.1 IPC 脏行增量二进制化与帧合并背压（Issue #6）
- **现状核查**：
  - 当前 `wmux-daemon/src/state.rs` 的 `handle_pty_output` 在每次 PTY 读出字节后立即生成整屏 `TerminalScreen` 并经 JSON 序列化广播。以 `120x36` 网格计，单帧包含 4,320 个 `TerminalCell` JSON 对象（单帧约 180~260 KB JSON 文本），高频输出时序列化 CPU 占比极高。
- **技术可行性与选型**：
  1. **零新增依赖的紧凑二进制编解码**：`wmux-protocol` 当前通过 4 字节大端长度前缀分帧。可在长度前缀后引入协议帧类型标志字节（例如 `0x00`/`{` 兼容 JSON 控制帧，`0x01` 标识紧凑二进制 `ScreenDelta` 帧），手写 ~150 行定长小端字节读写器（自带边界长度校验），无需引入 `bincode` 等额外序列化库。单行增量编码仅需约 `200~600 Bytes`，带宽下降 **95%+**。
  2. **脏行提取算法**：注意 `alacritty_terminal` 的 `Term::damage()` 仅跟踪底层实时屏幕局部损伤，当用户处于滚动回看（`display_offset > 0`）或发生全屏滚屏时直接比较可见行 64-bit FNV/FX 哈希（`rows <= 200`，计算耗时 `< 15 µs`）反而更简单、确定性更高且天然兼容滚动视口！服务端为每个 Pane 缓存上一次已广播的 `Vec<u64>` 行哈希，仅下发哈希发生变化的 `(row_idx, cells)`。
  3. **服务端 10ms 帧合并（Coalescing）**：在 `DaemonService` 为活跃输出 Pane 维护原子/布尔 `dirty` 标志与单实例 `tokio::time::sleep(Duration::from_millis(10))` 刷新任务，既保证交互按键延迟无感（100 FPS 级响应），又将每秒数千次 PTY 碎片读取收敛为最多 60~100 次增量推送。

### 2.2 GPUI 0.2.2 交互能力边界（Issues #6、#7、#10）
- **技术核查**：
  - **Box-Drawing 几何自绘**：`crates/wmux-app/src/ui/terminal_element.rs` 已实现自定义 `gpui::Element`（`TerminalCanvas::paint`），内部直接使用 `window.paint_quad(fill(...))` 绘制背景块与光标。因此对 `─ │ ┌ ┐ └ ┘ ├ ┤ ┬ ┴ ┼` 等线框字符直接在 `paint` 阶段基于单元格像素边界绘制 1~2px 实心 `Quad`，技术上 100% 原生支持且零字体依赖。
  - **Tab / Workspace 拖拽排序**：`WmuxApp` 已通过 `MouseDown` / `MouseMove` / `MouseUp` 自主管理分屏线拖拽（`ActiveSplitDrag`）与 AI 侧边栏宽度拖拽。沿用同一轻量状态机模式记录 `DraggingItem { kind: TopTab | Workspace, id, current_hover_idx }` 即可稳定实现拖拽排序与插入线预览，避免跨平台拖拽 API 在无边框自定义标题栏窗口上的兼容坑。
  - **正则表达式搜索零新增依赖**：经查 `Cargo.lock` 已包含 `regex` 与 `regex-automata`（由 `tracing-subscriber` / `alacritty_terminal` 传递引入）。在 `wmux-daemon/Cargo.toml` 直接显式声明 `regex` 不会增加额外编译树负担，且需限制正则编译大小（`size_limit`）防范恶意正则消耗内存。
  - **`config.toml` 热重载**：无需引入 `notify` 文件监控库（避免常驻目录句柄占用），在 `WmuxApp` 已有异步循环中每 1 秒检查一次 `std::fs::metadata(config_path)` 的 `(modified, len)` 二元组即可低开销精准感知文件保存。

### 2.3 受控文件 Diff 编辑、多协议 SSE 与本地 MCP（Issue #8）
- **行级 Diff 与原子回滚**：
  - 单次 AI 代码补丁通常在数百至数千行以内。实现一套带行数上限保护（如超过 5,000 行自动退化为行哈希锚点对比）的纯 Rust Myers / LCS 行级 Diff 算法仅需约 150 行代码，即可精确生成 `Context / Insert / Delete` 视图供侧边栏与 `CodeEditor` 渲染。
  - 写入前读取原文件字节（`Option<Vec<u8>>`）存入当前会话 `UndoEntry`，写入时采用同目录临时文件 + `fs::rename`（或直接保持原文件权限覆写）并严格保留原文件 CRLF/LF 行尾风格。
- **Anthropic / Gemini 原生流式协议**：
  - 现有 `ai.rs` 已基于 `winhttp.dll` 实现完整分块读取与 SSE 行解析器（`SseDecoder`）。
  - Anthropic Messages API 仅需将请求头调整为 `x-api-key` + `anthropic-version: 2023-06-01` 并解析 `content_block_start / content_block_delta / message_delta` 事件；Gemini StreamGenerateContent（`?alt=sse`）直接复用标准 `data: {...}` JSON 行解析 `candidates[0].content.parts`。二者均可 100% 复用现有 `winhttp_ffi` 管道。
- **本地 Stdio MCP 客户端**：
  - MCP 标准传输层为子进程 `stdin/stdout` 上的换行分隔 JSON-RPC 2.0 消息（`initialize` -> `notifications/initialized` -> `tools/list` -> `tools/call`）。使用 `tokio::process::Command`（附加 `CREATE_NO_WINDOW = 0x0800_0000` 防止弹出黑框，退出时纳入进程清理）即可零依赖实现完整 MCP 客户端。

### 2.4 CMD 与 WSL 免侵入 `OSC 7 + OSC 133` 注入（Issue #8）
- **技术难点与可行方案**：
  1. **`cmd.exe` 的限制与解法**：
     - CMD 支持在环境变量 `PROMPT` 中使用 `$e` 输出 ESC（`0x1B`）以及 `$p` 输出当前盘符路径！例如注入 `PROMPT=$e]7;file:///$p$e\$p$g` 可原生实现零开销 `OSC 7` 目录实时同步！
     - 但注意：**CMD 的 `PROMPT` 宏本身没有直接展开上一条命令 `%ERRORLEVEL%` 的转义符**（在 `SET PROMPT=...` 时 `%ERRORLEVEL%` 会被静态展开，除非开启延迟变量扩展 `/V:ON` 或借助 `cmd /k` 初始化钩子）。若强开 `/V:ON` 会改变用户命令中 `!` 感叹号的转义语义！
     - **稳妥方案**：CMD 默认安全注入 `PROMPT=$e]9;9;"$p"$e\$p$g`（Windows Terminal 同款 ConEmu `OSC 9;9` CWD 协议，`wmux-daemon/src/terminal.rs` 第 146 行已原生支持解析 `OSC 9;9`！）；而当 AI 工具 `run_command` 在 CMD 分屏执行命令时，由命令包装器在命令行尾部透明追加 `& echo ^<ESC^>]133;D;%ERRORLEVEL%^<BEL^>`（或哨兵回显过滤），既 100% 拿到精确 `%ERRORLEVEL%`，又绝不开启 `/V:ON` 破坏用户交互式 `!` 语法！
  2. **WSL（`bash` / `zsh`）解法**：
     - 通过 `WSLENV` 传递初始化环境变量（如 `PROMPT_COMMAND`），并将 WSL Linux 路径经 `wslpath -w "$PWD"`（仅在 `$PWD` 位于 `/mnt/<drive>` 时转换，Linux 原生路径保留展示）结合 `printf '\033]133;D;%s\007'` 上报命令完成退出码，免修改用户 `~/.bashrc`。

### 2.5 `.wmux.toml` 编排与 Git Worktree（Issue #9）
- **`.wmux.toml` 解析**：仓库已有 `toml = "0.8"`，可直接反序列化分屏配置树。核心风险是**不可信仓库自动命令注入（RCE 风险）**，通过「未信任仓库仅构建空 Shell 分屏骨架 + 显式列出待执行命令弹窗授权 + SHA-256 哈希绑定」可彻底阻断安全风险。
- **Git Worktree 管理**：直接复用本机 `git worktree add` / `git worktree list --porcelain` / `git worktree remove` 命令（附加 `CREATE_NO_WINDOW`），默认将并行 Worktree 创建在同级 `<repo>-wt/<branch_slug>` 目录下，路径清晰且不污染原仓库内部目录。

---

## 3. 核心风险矩阵与缓解措施

| 风险项 | 等级 | 影响面 | 缓解与兜底设计 |
| --- | --- | --- | --- |
| **增量屏幕帧失步导致残影** | 中 | 终端局部字符显示陈旧 | 每帧携带单调递增 `pane_seq`；客户端检测到跳号、网格行列变更或切换激活 Pane 时立即请求/下发全量基线帧自愈。 |
| **CMD 开启延迟扩展破坏 `!` 语义** | 高 | 用户输入含 `!` 的命令异常 | 严禁全局向用户 CMD 传 `/V:ON`；CWD 采用 `PROMPT` 原生 `$e]9;9;"$p"$e\`，AI `run_command` 采用命令级哨兵捕获 `%ERRORLEVEL%`。 |
| **MCP 子进程僵尸残留或挂死** | 中 | 关窗后残留外部 Node/Python 进程 | MCP 子进程统一设置 `kill_on_drop(true)` + `CREATE_NO_WINDOW`，并在每次 RPC 请求施加严格超时（默认 30s）与输出字节上限（8 KiB）。 |
| **AI `edit_file` 破坏原文件编码或换行** | 中 | Windows 脚本/源码 Git Diff 全红 | 读取时检测 UTF-8 BOM 与 CRLF/LF 风格，写入时原样还原；非 UTF-8 文本明确拒绝修改并提示用户手动处理。 |
| **大跨度一次性重构引发回归** | 中 | 5 个阶段改动面广 | 严格按 Issue 分批落地，每完成一个阶段必须通过全量 `cargo test --workspace` + 双轴 Code Review 后再进入下一阶段。 |
