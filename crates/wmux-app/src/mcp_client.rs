use crate::ai::truncate_tool_output;
use crate::ai_tools::{MAX_TOOL_OUTPUT_BYTES, MAX_TOOL_READ_LINES};
use crate::config::McpServerConfig;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 30_000;
pub const MCP_DISCOVERY_TIMEOUT_MS: u64 = 6_000;
const MAX_MCP_LINE_BYTES: usize = 512 * 1024;
const MCP_CHANNEL_BOUND: usize = 64;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolSpec {
    pub server_name: String,
    pub tool_name: String,
    pub namespaced_name: String,
    pub description: String,
    pub input_schema: Value,
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "tool".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn build_namespaced_mcp_name(server_name: &str, tool_name: &str) -> String {
    let srv = sanitize_slug(server_name);
    let tool = sanitize_slug(tool_name);
    let full = format!("mcp__{srv}__{tool}");
    full.chars().take(64).collect()
}

pub fn mcp_tool_to_openai_schema(spec: &McpToolSpec) -> Value {
    let params = if spec.input_schema.is_object() {
        spec.input_schema.clone()
    } else {
        json!({ "type": "object", "properties": {} })
    };
    json!({
        "type": "function",
        "function": {
            "name": spec.namespaced_name,
            "description": format!("[MCP:{}] {}", spec.server_name, spec.description),
            "parameters": params,
        }
    })
}

/// Reads one newline-terminated line with a hard memory ceiling (`max_bytes`).
/// Oversized lines are drained to `\n` without allocating unbounded memory and return `Ok(None)`.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<usize>> {
    buf.clear();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() && !oversized {
                return Ok(Some(0));
            }
            return Ok(if oversized { None } else { Some(buf.len()) });
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if !oversized {
                if buf.len() + take <= max_bytes {
                    buf.extend_from_slice(&available[..take]);
                } else {
                    oversized = true;
                    buf.clear();
                }
            }
            reader.consume(take);
            return Ok(if oversized { None } else { Some(buf.len()) });
        }
        let avail_len = available.len();
        if !oversized {
            if buf.len() + avail_len <= max_bytes {
                buf.extend_from_slice(available);
            } else {
                oversized = true;
                buf.clear();
            }
        }
        reader.consume(avail_len);
    }
}

#[cfg(windows)]
mod win_job {
    type Handle = isize;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> Handle;
        fn CloseHandle(h_object: Handle) -> i32;
        fn CreateJobObjectW(
            lp_job_attributes: *const core::ffi::c_void,
            lp_name: *const u16,
        ) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_info_class: i32,
            lp_job_object_info: *const core::ffi::c_void,
            cb_job_object_info_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
    }

    /// Per-session Windows Job Object with `KILL_ON_JOB_CLOSE` so closing/dropping kills the
    /// entire MCP process tree (e.g. `npx.cmd` -> `node.exe` or `uvx` -> `python.exe`).
    pub struct SessionJobGuard(Handle);

    impl SessionJobGuard {
        pub fn attach(pid: u32) -> Option<Self> {
            if pid == 0 {
                return None;
            }
            unsafe {
                let job = CreateJobObjectW(core::ptr::null(), core::ptr::null());
                if job == 0 {
                    return None;
                }
                let mut info = JobObjectExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    &info as *const _ as *const core::ffi::c_void,
                    core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                );
                if ok == 0 {
                    CloseHandle(job);
                    return None;
                }
                let h_proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if h_proc != 0 {
                    let _ = AssignProcessToJobObject(job, h_proc);
                    CloseHandle(h_proc);
                }
                Some(Self(job))
            }
        }
    }

    impl Drop for SessionJobGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    CloseHandle(self.0);
                }
                self.0 = 0;
            }
        }
    }
}

struct ChildGuard {
    child: Child,
    #[cfg(windows)]
    _job: Option<win_job::SessionJobGuard>,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // Drop job guard before/after kill so entire descendant tree terminates immediately.
        #[cfg(windows)]
        {
            self._job = None;
        }
        let _ = self.child.wait();
    }
}

struct StdioMcpSession {
    // Field drop order: `stdin` drops first (signals EOF), then `_child` kills the process tree.
    stdin: Option<std::process::ChildStdin>,
    rx: mpsc::Receiver<Value>,
    _child: ChildGuard,
}

impl StdioMcpSession {
    fn spawn(cfg: &McpServerConfig) -> Result<Self> {
        let cmd_str = cfg.command.trim();
        if cmd_str.is_empty() {
            bail!("MCP 服务 `{}` 的 command 不能为空", cfg.name);
        }
        let mut cmd = Command::new(cmd_str);
        cmd.args(&cfg.args)
            .envs(&cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("无法启动 MCP 服务 `{}` ({cmd_str})", cfg.name))?;
        #[cfg(windows)]
        let job = win_job::SessionJobGuard::attach(child.id());
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("MCP 服务 `{}` 缺少 stdin 管道", cfg.name))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("MCP 服务 `{}` 缺少 stdout 管道", cfg.name))?;

        let (tx, rx) = mpsc::sync_channel::<Value>(MCP_CHANNEL_BOUND);
        std::thread::Builder::new()
            .name(format!("wmux-mcp-read-{}", sanitize_slug(&cfg.name)))
            .spawn(move || {
                let mut reader = BufReader::new(stdout.take(u64::MAX));
                let mut buf = Vec::with_capacity(4096);
                loop {
                    match read_bounded_line(&mut reader, &mut buf, MAX_MCP_LINE_BYTES) {
                        Ok(Some(0)) | Err(_) => break,
                        Ok(None) => continue,
                        Ok(Some(_)) => {}
                    }
                    let line = String::from_utf8_lossy(&buf);
                    let trimmed = line.trim();
                    if !trimmed.starts_with('{') {
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                        && tx.send(val).is_err()
                    {
                        break;
                    }
                }
            })
            .ok();

        Ok(Self {
            stdin: Some(stdin),
            rx,
            _child: ChildGuard {
                child,
                #[cfg(windows)]
                _job: job,
            },
        })
    }

    fn send_json(&mut self, msg: &Value) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("MCP stdin already closed"))?;
        let mut raw = serde_json::to_vec(msg)?;
        raw.push(b'\n');
        stdin.write_all(&raw)?;
        stdin.flush()?;
        Ok(())
    }

    fn recv_response(
        &self,
        expected_id: u64,
        deadline: Instant,
        server_name: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value> {
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                bail!("MCP 服务 `{server_name}` 调用已取消");
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("MCP 服务 `{server_name}` 响应超时");
            }
            let remaining = deadline.saturating_duration_since(now);
            let slice = if cancel.is_some() {
                remaining.min(Duration::from_millis(50))
            } else {
                remaining
            };
            let msg = match self.rx.recv_timeout(slice) {
                Ok(v) => v,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        bail!("MCP 服务 `{server_name}` 响应超时");
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("MCP 服务 `{server_name}` 进程提前退出");
                }
            };
            if msg.get("id").and_then(|v| v.as_u64()) != Some(expected_id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                let err_msg = err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown MCP error");
                bail!("MCP 服务 `{server_name}` 返回错误: {err_msg}");
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn handshake(
        &mut self,
        deadline: Instant,
        server_name: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<()> {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "wmux",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }))?;
        let _ = self.recv_response(1, deadline, server_name, cancel)?;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))?;
        Ok(())
    }
}

pub fn list_server_tools_blocking(
    cfg: &McpServerConfig,
    timeout_ms: u64,
) -> Result<Vec<McpToolSpec>> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(200));
    let mut sess = StdioMcpSession::spawn(cfg)?;
    sess.handshake(deadline, &cfg.name, None)?;

    sess.send_json(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    }))?;
    let result = sess.recv_response(2, deadline, &cfg.name, None)?;
    let tools_arr = result
        .get("tools")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::with_capacity(tools_arr.len());
    for item in tools_arr {
        let Some(tool_name) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let input_schema = item
            .get("inputSchema")
            .or_else(|| item.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        out.push(McpToolSpec {
            server_name: cfg.name.clone(),
            tool_name: tool_name.to_string(),
            namespaced_name: build_namespaced_mcp_name(&cfg.name, tool_name),
            description,
            input_schema,
        });
    }
    Ok(out)
}

pub fn call_server_tool_blocking(
    cfg: &McpServerConfig,
    tool_name: &str,
    arguments: &Value,
    timeout_ms: u64,
) -> Result<String> {
    call_server_tool_blocking_cancellable(cfg, tool_name, arguments, timeout_ms, None)
}

pub fn call_server_tool_blocking_cancellable(
    cfg: &McpServerConfig,
    tool_name: &str,
    arguments: &Value,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
) -> Result<String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        bail!("MCP 服务 `{}` 调用已取消", cfg.name);
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(200));
    let mut sess = StdioMcpSession::spawn(cfg)?;
    sess.handshake(deadline, &cfg.name, cancel)?;

    sess.send_json(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments,
        }
    }))?;
    let result = sess.recv_response(2, deadline, &cfg.name, cancel)?;
    let is_tool_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut text_parts = Vec::new();
    if let Some(content) = result.get("content").and_then(|v| v.as_array()) {
        for block in content {
            if let Some(txt) = block.get("text").and_then(|v| v.as_str()) {
                text_parts.push(txt.to_string());
            } else {
                text_parts.push(block.to_string());
            }
        }
    } else if !result.is_null() {
        text_parts.push(result.to_string());
    }

    let combined = if text_parts.is_empty() {
        "(MCP 工具返回空结果)".to_string()
    } else {
        text_parts.join("\n")
    };
    let clipped = truncate_tool_output(&combined, MAX_TOOL_READ_LINES, MAX_TOOL_OUTPUT_BYTES);
    if is_tool_error {
        bail!("{clipped}");
    }
    Ok(clipped)
}

pub const MCP_DYNAMIC_DISCOVERY_THRESHOLD: usize = 15;

/// Ranks cached MCP tool specs against a natural-language or keyword query so large MCP setups
/// (> 15 tools) can dynamically load only the relevant tool schemas without bloating prompts.
pub fn search_mcp_tool_specs<'a>(
    specs: &'a [McpToolSpec],
    query: &str,
    limit: usize,
) -> Vec<&'a McpToolSpec> {
    let tokens: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return specs.iter().take(limit).collect();
    }
    let mut scored: Vec<(i32, &'a McpToolSpec)> = Vec::new();
    for spec in specs {
        let name_l = spec.tool_name.to_ascii_lowercase();
        let srv_l = spec.server_name.to_ascii_lowercase();
        let ns_l = spec.namespaced_name.to_ascii_lowercase();
        let desc_l = spec.description.to_ascii_lowercase();
        let mut score = 0i32;
        for tok in &tokens {
            if name_l == *tok {
                score += 120;
            } else if name_l.contains(tok) {
                score += 70;
            } else if srv_l == *tok || srv_l.contains(tok) {
                score += 50;
            } else if ns_l.contains(tok) {
                score += 40;
            } else if desc_l.contains(tok) {
                score += 25;
            }
        }
        if score > 0 {
            scored.push((score, spec));
        }
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.namespaced_name.cmp(&b.1.namespaced_name))
    });
    scored.into_iter().take(limit).map(|(_, s)| s).collect()
}

pub fn discover_all_mcp_tools(
    servers: &[McpServerConfig],
    timeout_ms: u64,
    cancel: &AtomicBool,
) -> (Vec<McpToolSpec>, Vec<String>) {
    let mut all_tools = Vec::new();
    let mut warnings = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();

    for srv in servers {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !srv.enabled {
            continue;
        }
        match list_server_tools_blocking(srv, timeout_ms) {
            Ok(tools) => {
                for mut spec in tools {
                    // Resolve 64-char truncation or cross-server collisions deterministically.
                    let base = spec.namespaced_name.clone();
                    let mut candidate = base.clone();
                    let mut suffix = 2usize;
                    while !used_names.insert(candidate.clone()) {
                        let tag = format!("_{suffix}");
                        let prefix: String = base.chars().take(64 - tag.len()).collect();
                        candidate = format!("{prefix}{tag}");
                        suffix += 1;
                    }
                    spec.namespaced_name = candidate;
                    all_tools.push(spec);
                }
            }
            Err(err) => warnings.push(format!("MCP 服务 `{}` 不可用: {err:#}", srv.name)),
        }
    }
    (all_tools, warnings)
}
