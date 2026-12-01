# `wmux` v0.2 增量需求规格说明书（基于 GitHub Issues #4、#5）

> **生成日期**：2026-12-01  
> **关联 Issue**：
> - [Issue #5 - 20261201 BUG反馈](https://github.com/nebulahu/wmux/issues/5)（含补充评论）
> - [Issue #4 - 20261201 - 需求](https://github.com/nebulahu/wmux/issues/4)
> **适用范围**：`wmux-protocol`、`wmux-daemon`、`wmux-cli`、`wmux-app`

---

## 1. Issue 原始反馈汇总与根因拆解

### 1.1 Issue #5：`20261201 BUG反馈`（Label: `bug`）

| 编号 | 原始反馈（含截图与评论） | 现象与根因定位 |
| --- | --- | --- |
| **ISS-5.1** | 多行输入的时候可能会出现顶部提示符光标错位、底部残留旧提示符行（如 `PS D:\webcode\asus-plus> cl`、`PS D:\webcode> cd`） | 1. **新建会话初始尺寸竞态**：服务端默认以硬编码 `120x36` / `80x24` 拉起 ConPTY，GUI 首帧再发送 `ResizePane`，导致 PowerShell 启动期间触发 ConPTY 二次重排（Reflow）与游标行号错位。<br>2. **多行粘贴换行符与按键编码缺陷**：粘贴未将裸 `\n`（LF）规范化，在未开启 `bracketed_paste` 的 Windows PowerShell 5.1（`PSReadLine 2.0`）中触发 `Ctrl+J` 多行重绘异常；`Shift+Enter` / `Alt+Enter` 未区分修饰键，直接发送 `\r` 提交。<br>3. **输入未自动归位滚动视口**：当 `display_offset > 0` 时输入未自动滚回实时底部。<br>4. **后台守护进程跨版本驻留**：升级 `wmux.exe` 后旧版 `wmuxd.exe` 仍驻留后台，导致旧版渲染/网格与状态行为残留。 |
| **ISS-5.2** | 开多个 Tab 的 Workspace 都在一起（顶部打开 `main`、`tab-2` 时，左侧 `WORKSPACES` 仍混列多个同名 `Administrator`） | 1. **后台旧版 `wmuxd` 未自动热升级**：缺少 IPC 协议版本校验，新版客户端连上无 `top_tabs` 隔离能力的旧版 `wmuxd`。<br>2. **快照迁移与归属校验**：旧快照无 `top_tabs` 时所有历史 Workspace 被堆叠到同一 Tab，且同目录新建 Workspace 全部取目录名 `Administrator` 难以区分。<br>3. **前端工作区列表展示**：需严格保证任意时刻侧边栏仅展示当前激活顶部 Tab 归属的 Workspace，切换/新建/关闭顶部 Tab 完全独立。 |
| **ISS-5.3** | （评论补充）需要当前可以选中的内容点击复制，有链接可以点击跳转浏览器 | 1. 终端拖选文本后缺少直观的**悬浮“点击复制”按钮**与右键复制菜单（原右键直接触发粘贴，易误触）。<br>2. 终端画布未对 `http://` / `https://` 链接进行识别、悬停高亮与点击调用系统浏览器打开。 |

### 1.2 Issue #4：`20261201 - 需求`

| 编号 | 原始反馈（含参考图） | 核心诉求拆解 |
| --- | --- | --- |
| **ISS-4.1** | 希望能加入右键，打开即是当前目录，并且合并到 `wmux` 窗口，新增一个 Tab、一个 Workspace | 1. 支持注册/卸载 Windows 资源管理器右键菜单（文件夹空白处、文件夹图标、磁盘根目录，基于 `HKCU` 免管理员权限生效）。<br>2. 右键触发时以目标目录作为工作目录，在 `wmuxd` 中**新增一个独立顶部 Tab 及其专属 Workspace**。<br>3. **单窗口合并**：若已有 `wmux` GUI 窗口运行，绝不新开第二个窗口，而是将新 Tab 合并进现有窗口并自动恢复/置顶聚焦；若当前无 GUI 窗口，则拉起单窗口并直接聚焦该新 Tab。 |
| **ISS-4.2** | 希望可以接入 AI，可以分析你的意图，像阿里云服务器（ECS Workbench AI 终端）一样，给出建议、命令之类的 | 对标阿里云 AI 终端体验：<br>1. **模式切换栏**：支持 `Shell` 模式与 `Agent` 模式切换（`Ctrl+Shift+I`），提供模式说明浮层（`?`）与 `Ctrl+Shift+Y` 命令助手。<br>2. **自然语言意图转命令**：在 `Agent` 模式下自动区分常规 Shell 命令（直接透传执行）与自然语言需求（调用 AI 结合 Windows/Shell/CWD/终端上下文生成命令与说明，由用户按 `Enter` 确认执行、`Tab` 填入终端修改或 `Esc` 取消）；支持 `Shift+Enter` 强制触发 AI 意图解析。<br>3. **终端报错智能感知（`💡` 诊断）**：自动检测终端命令执行报错，浮现 `💡 AI 诊断` 提示，一键分析报错原因并给出修复命令建议。<br>4. **通用模型配置**：支持 OpenAI 兼容接口（阿里云百炼 Qwen、DeepSeek、OpenAI、本地 Ollama 等），支持可视化配置弹窗与 `config.toml` 持久化，密钥脱敏存储展示。 |

---

## 2. 功能需求规格（Functional Requirements）

### FR-9：多行输入稳定性与守护进程协议自愈（对应 ISS-5.1、ISS-5.2）
1. **守护进程协议版本握手与无感热升级**：
   - `wmux-protocol` 定义 `PROTOCOL_VERSION`，`DaemonStatusInfo` 返回当前守护进程协议版本。
   - `DaemonClient::connect_or_spawn` 连接已有管道后校验 `protocol_version`；若发现旧版 `wmuxd` 驻留后台，自动发送 `ShutdownDaemon`（先原子落盘 `snapshot.json`）并拉起新版 `wmuxd.exe`。
2. **Pane 初始网格尺寸透传**：
   - `CreateWorkspace`、`CreateTab`、`SplitPane`、`OpenDirectory` 支持携带客户端计算的初始 `(cols, rows)`，避免首帧 `120x36` → 真实视口尺寸的二次 ConPTY 重排。
3. **多行粘贴与换行快捷键规范化**：
   - 剪贴板多行文本粘贴：当目标终端开启 `bracketed_paste (?2004h)` 时，统一包裹 `\x1b[200~...\x1b[201~` 并将 `\r\n`/`\n` 规范化为 `\r`；当未开启 `bracketed_paste`（如 PowerShell 5.1 / CMD）时，将 `\r\n` 与裸 `\n` 规范化为 `\r`，杜绝裸 `0x0A` 导致 `PSReadLine` 光标行号失步与底部残留提示符。
   - 按键编码：`Shift+Enter` 在普通终端模式下编码为 `\n`（`0x0A`，支持多行续行），`Alt+Enter` 编码为 `\x1b\r`。
   - 发送终端输入时自动将滚动回看偏移 `display_offset` 归零，确保光标与实时输入行始终可见。

### FR-10：顶部 Tab 与侧边栏 Workspace 严格隔离（对应 ISS-5.2）
1. **1:1 归属隔离**：
   - 每个顶部 Tab 独立持有专属 `workspace_ids` 列表与 `active_workspace`；新建顶部 Tab 自动创建并绑定一个独立初始 Workspace；侧边栏 `+ New` 仅在当前激活顶部 Tab 内新增 Workspace。
   - 侧边栏渲染与 `Alt+1..9` 快捷键严格限定在当前激活顶部 Tab 的 Workspace 集合内。
2. **同名目录自动区分**：
   - 当同一顶部 Tab 内存在同名默认目录（如多个 `Administrator`）时，自动追加序号（如 `Administrator-2`），避免卡片无法区分。

### FR-11：终端选区点击复制与 URL 链接点击跳转（对应 ISS-5.3）
1. **选区悬浮操作条与右键菜单**：
   - 鼠标在终端内拖选非空文本后，在选区附近显示悬浮操作按钮：**`复制`**（若选区包含有效 `http/https` 链接，同时展示 **`打开链接`**；同时支持 **`问 AI`** 快速分析选中内容）。点击“复制”立即写入系统剪贴板、清除选区并展示短暂“已复制”反馈提示。
   - 终端内右键点击弹出上下文菜单（`复制`、`粘贴`、`打开链接`、`在此目录新建 Tab`、`切换 AI 模式`），避免误触直接向运行中的 Shell 灌入大段剪贴板内容。
2. **终端 URL 自动识别与点击跳转**：
   - 实时识别终端屏幕行（含跨行折行）中的 `http://`、`https://`、`www.` 链接，智能剥离末尾配对括号与标点符号。
   - 鼠标悬停在链接上时光标切换为手型（`PointingHand`）并绘制高亮下划线；左键单击（非拖拽选区）经严格协议白名单校验（仅允许 `http://` 与 `https://`）后调用系统默认浏览器打开该链接。

### FR-12：Windows 资源管理器右键“在此处打开 wmux”与单窗口合并（对应 ISS-4.1）
1. **目录打开与单实例窗口合并**：
   - 新增 IPC 请求 `ClientRequest::OpenDirectory` 与 CLI 子命令 `wmux open [path]`（及 GUI 启动参数 `--open-dir <path>`）。
   - 路径规范化：正确处理磁盘根目录（如 `D:\`）、含空格目录、末尾反斜杠与相对路径，剥离 `\\?\` 前缀以兼容 CMD / PowerShell。
   - `wmuxd` 收到 `OpenDirectory` 后，新建一个以目标目录名命名的独立顶部 Tab 及专属 Workspace（初始 `cwd` 指向目标目录），并切换为当前激活项：
     - **已有 GUI 窗口在线**：广播窗口聚焦与激活事件，已有 `wmux` 窗口自动从后台/最小化状态恢复并置顶聚焦（配合 `AllowSetForegroundWindow` 确保跨进程前置成功），短进程立即退出，实现无闪烁单窗口合并。
     - **无 GUI 窗口在线**：拉起/进入单实例 `wmux` 窗口并直接定位到新建 Tab（跳过首次使用引导遮罩）。
2. **右键菜单管理（免管理员权限）**：
   - 基于 `HKCU\Software\Classes` 注册/卸载以下三类右键入口：`Directory\Background\shell\wmux`（文件夹空白处）、`Directory\shell\wmux`（文件夹图标）、`Drive\shell\wmux`（磁盘驱动器）。
   - 提供 CLI 命令 `wmux context-menu install | uninstall | status` 以及 GUI 侧边栏/说明页一键注册与取消注册开关。

### FR-13：阿里云风格 AI 终端意图助手与报错诊断（对应 ISS-4.2）
1. **双模式与快捷入口**：
   - 每个终端 Pane 支持 **`Shell` 模式** 与 **`Agent` 模式**（快捷键 `Ctrl+Shift+I` 或点击 Pane 顶部工具栏切换），附带 `?` 模式说明提示与 **`Ctrl+Shift+Y` 命令助手**。
2. **自然语言意图分析与命令确认执行**：
   - 在 `Agent` 模式下：
     - **智能分流**：常规单条合法 Shell 命令可直接回车透传至 PTY 执行；自然语言描述自动路由至 AI 引擎分析意图；按下 **`Shift+Enter`** 强制将当前输入作为自然语言交由 AI 处理。
     - **AI 建议卡片**：结合当前 OS（Windows）、Shell Profile、工作目录 `cwd` 与最近终端屏幕上下文，生成意图说明、目标命令与风险等级提示（对删除/重置等高危命令展示醒目风险警示）。
     - **确认交互**：用户可按 `Enter`（或点击“确认执行”）发送至当前 Pane 执行、按 `Tab`（或点击“填入终端”）写入命令行继续编辑、点击“复制”或按 `Esc` 取消。
3. **终端报错智能感知（`💡` 一键诊断）**：
   - 自动监测命令非零退出码（`OSC 133`）及终端近期输出中的常见报错模式（如 `CommandNotFoundException`、`command not found`、`invalid option`、`is not recognized`、`error:`、`fatal:` 等）。
   - 检测到报错时在终端底部状态条显示 `💡 AI 诊断报错` 提示，点击后自动截取近期终端上下文交由 AI 分析原因并给出修复建议与可执行命令。
4. **OpenAI 兼容模型接入与安全存储**：
   - 基于 Windows 原生 `winhttp.dll`（零额外外部 DLL 依赖，自动复用系统代理与原生 TLS）调用任意 OpenAI Chat Completions 兼容接口（内置阿里云百炼 Qwen、DeepSeek、OpenAI、本地 Ollama 预设）。
   - 配置持久化于 `%APPDATA%\wmux\config.toml` 的 `[ai]` 表，同时支持环境变量读取密钥；GUI 内置可视化 **AI 设置弹窗**；日志与报错信息严格脱敏 API Key，网络请求设置明确超时与响应大小上限。

---

## 3. 验收标准（Acceptance Criteria）

1. **AC-1（多行输入与升级自愈）**：粘贴含 `\n` 或 `\r\n` 的多行脚本、输入超长折行命令或按 `Shift+Enter` 时，终端光标位置准确，无底部残留旧提示符；旧版 `wmuxd` 运行时启动新版客户端可自动平滑升级守护进程。
2. **AC-2（Tab 与 Workspace 隔离）**：点击 `+ Tab` 新建多个顶部标签后，每个顶部 Tab 拥有独立的侧边栏 Workspace 列表，切换顶部 Tab 时侧边栏实时切换，互不混杂。
3. **AC-3（选区复制与链接跳转）**：鼠标拖选终端文字后出现“复制”悬浮按钮，点击即可复制到剪贴板；鼠标悬停终端内 `http(s)://` 链接显示下划线与手型光标，单击可在默认浏览器打开。
4. **AC-4（右键打开目录并合并窗口）**：执行右键菜单注册后，在任意文件夹右键选择“在此处打开 wmux”：若已有 `wmux` 窗口则合并进该窗口、新增对应目录名的顶部 Tab + Workspace 并置顶；若无窗口则打开 `wmux` 并定位到该目录。
5. **AC-5（AI 终端助手）**：`Ctrl+Shift+I` 切换 `Agent` 模式、`Ctrl+Shift+Y` 呼出命令助手；输入自然语言（或 `Shift+Enter`）可生成适配当前 Shell（PowerShell/CMD/Bash）的建议命令并经确认后执行；终端出现错误输出时展示 `💡` 提示并支持一键 AI 诊断；未配置 API Key 时可一键打开可视化 AI 配置窗口完成配置保存。
