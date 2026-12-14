use anyhow::{Context, Result};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use wmux_protocol::model::{PaneId, ShellProfile, TabId, WorkspaceId};

/// Creates `vi`/`vim` shim scripts inside `shim_dir` so typing `vi <file>` or
/// `vim +<line> <file>` inside a wmux terminal opens the built-in code editor.
pub fn ensure_editor_shims_at(shim_dir: &Path, wmux_exe: &Path) -> Result<()> {
    std::fs::create_dir_all(shim_dir)
        .with_context(|| format!("failed to create shim dir {}", shim_dir.display()))?;
    let exe_str = wmux_exe.to_string_lossy();
    let cmd_body = format!("@echo off\r\n\"{exe_str}\" edit %*\r\n");
    let sh_exe = exe_str.replace('\\', "/");
    let sh_body = format!("#!/bin/sh\nexec \"{sh_exe}\" edit \"$@\"\n");

    for name in ["vi", "vim"] {
        std::fs::write(shim_dir.join(format!("{name}.cmd")), &cmd_body)?;
        std::fs::write(shim_dir.join(name), &sh_body)?;
    }
    Ok(())
}

fn prepare_default_editor_shims() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let wmux_exe = current.parent()?.join("wmux.exe");
    if !wmux_exe.is_file() {
        return None;
    }
    let shim_dir = dirs::config_dir()?.join("wmux").join("shims");
    ensure_editor_shims_at(&shim_dir, &wmux_exe).ok()?;
    Some(shim_dir)
}

#[derive(Debug, Clone)]
pub struct PtySpawnRequest {
    pub workspace_id: WorkspaceId,
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub pipe_name: String,
    pub shell: ShellProfile,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Exited(Option<i32>),
}

pub trait PtyHandle: Send + Sync {
    fn write(&self, data: &[u8]) -> Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> Result<()>;
    fn kill(&self) -> Result<()>;
    fn shell_pid(&self) -> Option<u32> {
        None
    }
}

pub trait PtyBackend: Send + Sync {
    fn spawn(
        &self,
        req: PtySpawnRequest,
    ) -> Result<(Box<dyn PtyHandle>, mpsc::UnboundedReceiver<PtyEvent>)>;
}

struct ConPtyHandle {
    child_pid: Option<u32>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    killer: Arc<Mutex<Box<dyn ChildKiller + Send + Sync>>>,
}

impl PtyHandle for ConPtyHandle {
    fn write(&self, data: &[u8]) -> Result<()> {
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("pty writer poisoned"))?;
        writer.write_all(data)?;
        writer.flush()?;
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let master = self
            .master
            .lock()
            .map_err(|_| anyhow::anyhow!("pty master poisoned"))?;
        if let Some(m) = master.as_ref() {
            m.resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })?;
        }
        Ok(())
    }

    fn kill(&self) -> Result<()> {
        if let Some(pid) = self.child_pid {
            kill_process_tree(pid);
        }
        if let Ok(mut killer) = self.killer.lock() {
            let _ = killer.kill();
        }
        if let Ok(mut master) = self.master.lock() {
            master.take();
        }
        Ok(())
    }

    fn shell_pid(&self) -> Option<u32> {
        self.child_pid
    }
}

#[derive(Default)]
pub struct ConPtyBackend;

impl ConPtyBackend {
    pub fn new() -> Self {
        Self
    }
}

impl PtyBackend for ConPtyBackend {
    fn spawn(
        &self,
        req: PtySpawnRequest,
    ) -> Result<(Box<dyn PtyHandle>, mpsc::UnboundedReceiver<PtyEvent>)> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: req.rows.max(1),
                cols: req.cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open native ConPTY")?;

        let mut cmd = CommandBuilder::new(&req.shell.program);
        for arg in &req.shell.args {
            cmd.arg(arg);
        }
        if let Some(cwd) = &req.cwd
            && std::path::Path::new(cwd).exists()
        {
            cmd.cwd(cwd);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("WMUX_PANE_ID", req.pane_id.to_string());
        cmd.env("WMUX_TAB_ID", req.tab_id.to_string());
        cmd.env("WMUX_WORKSPACE_ID", req.workspace_id.to_string());
        cmd.env("WMUX_PIPE", &req.pipe_name);
        if let Some(shim_dir) = prepare_default_editor_shims() {
            let existing_path = std::env::var_os("PATH").unwrap_or_default();
            let mut entries = vec![shim_dir];
            entries.extend(std::env::split_paths(&existing_path));
            if let Ok(joined) = std::env::join_paths(entries) {
                cmd.env("PATH", joined);
            }
        }
        for (k, v) in &req.shell.env {
            if k.eq_ignore_ascii_case("WSLENV") {
                let mut entries: Vec<(String, String)> = Vec::new();
                let mut push_wslenv = |raw: &str| {
                    for seg in raw.split(':') {
                        let trimmed = seg.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let var_name = trimmed.split('/').next().unwrap_or(trimmed).to_string();
                        if let Some(pos) = entries
                            .iter()
                            .position(|(n, _)| n.eq_ignore_ascii_case(&var_name))
                        {
                            entries[pos].1 = trimmed.to_string();
                        } else {
                            entries.push((var_name, trimmed.to_string()));
                        }
                    }
                };
                if let Ok(existing) = std::env::var("WSLENV") {
                    push_wslenv(&existing);
                }
                push_wslenv(v);
                let merged = entries
                    .into_iter()
                    .map(|(_, seg)| seg)
                    .collect::<Vec<_>>()
                    .join(":");
                cmd.env(k, merged);
            } else {
                cmd.env(k, v);
            }
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to spawn shell {}", req.shell.program))?;
        drop(pair.slave);

        let child_pid = child.process_id();
        if let Some(pid) = child_pid {
            assign_pid_to_daemon_job(pid);
        }

        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = pair
            .master
            .take_writer()
            .context("failed to take PTY writer")?;

        let master = Arc::new(Mutex::new(Some(pair.master)));
        let exit_code_slot: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::unbounded_channel();

        // Dedicated child waiter thread: on Windows ConPTY, the output pipe stays open until
        // `ClosePseudoConsole` (dropping MasterPty) is invoked after child exit.
        let master_for_waiter = Arc::clone(&master);
        let exit_for_waiter = Arc::clone(&exit_code_slot);
        std::thread::Builder::new()
            .name(format!("wmux-wait-{}", req.pane_id.short()))
            .spawn(move || {
                let code = child.wait().ok().map(|s| s.exit_code() as i32);
                if let Ok(mut slot) = exit_for_waiter.lock() {
                    *slot = code;
                }
                // Give ConPTY a brief drain window to flush final output bytes before closing.
                std::thread::sleep(std::time::Duration::from_millis(60));
                if let Ok(mut m) = master_for_waiter.lock() {
                    m.take();
                }
            })
            .context("failed to spawn PTY waiter thread")?;

        let exit_for_reader = Arc::clone(&exit_code_slot);
        std::thread::Builder::new()
            .name(format!("wmux-pty-{}", req.pane_id.short()))
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.send(PtyEvent::Output(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let code = exit_for_reader.lock().ok().and_then(|s| *s);
                let _ = tx.send(PtyEvent::Exited(code));
            })
            .context("failed to spawn PTY reader thread")?;

        let handle = ConPtyHandle {
            child_pid,
            writer: Arc::new(Mutex::new(writer)),
            master,
            killer: Arc::new(Mutex::new(killer)),
        };
        Ok((Box::new(handle), rx))
    }
}

#[cfg(windows)]
mod win_proc {
    use std::collections::{HashMap, HashSet};
    use std::sync::OnceLock;

    type Handle = isize;
    const INVALID_HANDLE_VALUE: Handle = -1;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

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
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> Handle;
        fn Process32FirstW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> Handle;
        fn TerminateProcess(h_process: Handle, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
        fn CreateJobObjectW(lp_job_attributes: *const core::ffi::c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_info_class: i32,
            lp_job_object_info: *const core::ffi::c_void,
            cb_job_object_info_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
    }

    static DAEMON_JOB: OnceLock<Handle> = OnceLock::new();

    fn get_or_init_daemon_job() -> Handle {
        *DAEMON_JOB.get_or_init(|| unsafe {
            let job = CreateJobObjectW(core::ptr::null(), core::ptr::null());
            if job == 0 {
                return 0;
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
                0
            } else {
                job
            }
        })
    }

    pub fn assign_pid_to_daemon_job(pid: u32) {
        let job = get_or_init_daemon_job();
        if job == 0 || pid == 0 {
            return;
        }
        unsafe {
            let h_proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if h_proc != 0 {
                let _ = AssignProcessToJobObject(job, h_proc);
                CloseHandle(h_proc);
            }
        }
    }

    /// Walks all live processes via Toolhelp32 and terminates `root_pid` along with every
    /// descendant child/grandchild process so no background shells or servers leak.
    pub fn kill_process_tree(root_pid: u32) {
        if root_pid == 0 || root_pid == std::process::id() {
            return;
        }
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
            if snap != INVALID_HANDLE_VALUE && snap != 0 {
                let mut entry: ProcessEntry32W = core::mem::zeroed();
                entry.dw_size = core::mem::size_of::<ProcessEntry32W>() as u32;
                if Process32FirstW(snap, &mut entry) != 0 {
                    loop {
                        children_map
                            .entry(entry.th32_parent_process_id)
                            .or_default()
                            .push(entry.th32_process_id);
                        if Process32NextW(snap, &mut entry) == 0 {
                            break;
                        }
                    }
                }
                CloseHandle(snap);
            }

            let mut to_kill = Vec::new();
            let mut visited = HashSet::new();
            collect_descendants(root_pid, &children_map, &mut visited, &mut to_kill);

            // Terminate deepest descendants first, then the root shell itself.
            for pid in to_kill {
                if pid == std::process::id() {
                    continue;
                }
                let h_proc = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if h_proc != 0 {
                    let _ = TerminateProcess(h_proc, 1);
                    CloseHandle(h_proc);
                }
            }
        }
    }

    fn collect_descendants(
        pid: u32,
        children_map: &HashMap<u32, Vec<u32>>,
        visited: &mut HashSet<u32>,
        out: &mut Vec<u32>,
    ) {
        if !visited.insert(pid) {
            return;
        }
        if let Some(kids) = children_map.get(&pid) {
            for &kid in kids {
                collect_descendants(kid, children_map, visited, out);
            }
        }
        out.push(pid);
    }
}

#[cfg(not(windows))]
mod win_proc {
    pub fn assign_pid_to_daemon_job(_pid: u32) {}
    pub fn kill_process_tree(_root_pid: u32) {}
}

pub use win_proc::{assign_pid_to_daemon_job, kill_process_tree};
