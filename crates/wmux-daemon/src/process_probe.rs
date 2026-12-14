/// Returns true only when `child_creation_time` is known and not earlier than
/// `parent_creation_time`. On Windows, `th32ParentProcessID` is never cleared when a parent exits,
/// so a child created before our current parent process started belongs to an earlier dead owner
/// of the same PID (PID reuse) and must not be treated as a descendant.
pub(crate) fn is_descendant_created_after_parent(
    parent_creation_time: u64,
    child_creation_time: Option<u64>,
) -> bool {
    child_creation_time.is_some_and(|child_ct| child_ct >= parent_creation_time)
}

#[cfg(windows)]
mod win_probe {
    use super::is_descendant_created_after_parent;
    use std::collections::{HashMap, HashSet};
    use wmux_protocol::model::ProcessTelemetry;

    type Handle = isize;
    const INVALID_HANDLE_VALUE: Handle = -1;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_VM_READ: u32 = 0x0010;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const MIB_TCP_STATE_LISTEN: u32 = 2;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    impl FileTime {
        fn as_u64(self) -> u64 {
            ((self.dw_high_date_time as u64) << 32) | (self.dw_low_date_time as u64)
        }
    }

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
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        dw_state: u32,
        dw_local_addr: u32,
        dw_local_port: u32,
        dw_remote_addr: u32,
        dw_remote_port: u32,
        dw_owning_pid: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcp6RowOwnerPid {
        uc_local_addr: [u8; 16],
        dw_local_scope_id: u32,
        dw_local_port: u32,
        uc_remote_addr: [u8; 16],
        dw_remote_scope_id: u32,
        dw_remote_port: u32,
        dw_state: u32,
        dw_owning_pid: u32,
    }

    trait TcpListenerRow: Copy {
        fn state(&self) -> u32;
        fn local_port_raw(&self) -> u32;
        fn owning_pid(&self) -> u32;
    }

    impl TcpListenerRow for MibTcpRowOwnerPid {
        fn state(&self) -> u32 {
            self.dw_state
        }
        fn local_port_raw(&self) -> u32 {
            self.dw_local_port
        }
        fn owning_pid(&self) -> u32 {
            self.dw_owning_pid
        }
    }

    impl TcpListenerRow for MibTcp6RowOwnerPid {
        fn state(&self) -> u32 {
            self.dw_state
        }
        fn local_port_raw(&self) -> u32 {
            self.dw_local_port
        }
        fn owning_pid(&self) -> u32 {
            self.dw_owning_pid
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> Handle;
        fn Process32FirstW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> Handle;
        fn GetProcessTimes(
            h_process: Handle,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn TerminateProcess(h_process: Handle, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
        fn K32GetProcessMemoryInfo(
            process: Handle,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut core::ffi::c_void,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    #[derive(Clone)]
    struct ProcNode {
        pid: u32,
        name: String,
    }

    struct DescendantNode {
        pid: u32,
        name: String,
        depth: usize,
        creation_time: Option<u64>,
    }

    struct ProcessCandidate {
        has_ports: bool,
        depth: usize,
        memory_bytes: u64,
        pid: u32,
        name: String,
    }

    impl ProcessCandidate {
        fn priority_key(&self) -> (bool, usize, u64) {
            (self.has_ports, self.depth, self.memory_bytes)
        }
    }

    fn is_console_host(name: &str) -> bool {
        name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("openconsole.exe")
    }

    fn exe_name_from_wide(buf: &[u16; 260]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    unsafe fn query_handle_creation_time(handle: Handle, pid: u32) -> Option<u64> {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok = unsafe {
            GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user)
        };
        if ok != 0 {
            Some(creation.as_u64())
        } else {
            let err = unsafe { GetLastError() };
            tracing::debug!(pid, win32_error = err, "GetProcessTimes failed");
            None
        }
    }

    pub(crate) fn query_process_creation_time(pid: u32) -> Option<u64> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h == 0 {
                let err = GetLastError();
                tracing::debug!(
                    pid,
                    win32_error = err,
                    "OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION) failed for creation time"
                );
                return None;
            }
            let ct = query_handle_creation_time(h, pid);
            CloseHandle(h);
            ct
        }
    }

    fn snapshot_process_tree() -> (HashMap<u32, Vec<ProcNode>>, HashMap<u32, String>) {
        let mut children: HashMap<u32, Vec<ProcNode>> = HashMap::new();
        let mut names: HashMap<u32, String> = HashMap::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE || snap == 0 {
                let err = GetLastError();
                tracing::warn!(win32_error = err, "CreateToolhelp32Snapshot failed");
                return (children, names);
            }
            let mut entry: ProcessEntry32W = core::mem::zeroed();
            entry.dw_size = core::mem::size_of::<ProcessEntry32W>() as u32;
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let pid = entry.th32_process_id;
                    let ppid = entry.th32_parent_process_id;
                    let name = exe_name_from_wide(&entry.sz_exe_file);
                    names.insert(pid, name.clone());
                    children.entry(ppid).or_default().push(ProcNode { pid, name });
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            } else {
                let err = GetLastError();
                tracing::warn!(win32_error = err, "Process32FirstW failed");
            }
            CloseHandle(snap);
        }
        (children, names)
    }

    fn query_working_set_bytes(pid: u32) -> u64 {
        if pid == 0 {
            return 0;
        }
        unsafe {
            let mut h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid);
            if h == 0 {
                h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            }
            if h == 0 {
                let err = GetLastError();
                tracing::debug!(
                    pid,
                    win32_error = err,
                    "OpenProcess failed for working-set query"
                );
                return 0;
            }
            let mut counters = ProcessMemoryCounters {
                cb: core::mem::size_of::<ProcessMemoryCounters>() as u32,
                ..ProcessMemoryCounters::default()
            };
            let ok = K32GetProcessMemoryInfo(h, &mut counters, counters.cb);
            let err = if ok == 0 { GetLastError() } else { 0 };
            CloseHandle(h);
            if ok != 0 {
                counters.working_set_size as u64
            } else {
                tracing::debug!(pid, win32_error = err, "K32GetProcessMemoryInfo failed");
                0
            }
        }
    }

    fn snapshot_listening_tcp_ports() -> HashMap<u32, Vec<u16>> {
        let mut ports_by_pid: HashMap<u32, Vec<u16>> = HashMap::new();
        collect_tcp_ports_for_af(AF_INET, &mut ports_by_pid);
        collect_tcp_ports_for_af(AF_INET6, &mut ports_by_pid);
        for ports in ports_by_pid.values_mut() {
            ports.sort_unstable();
            ports.dedup();
        }
        ports_by_pid
    }

    unsafe fn parse_tcp_listener_rows<R: TcpListenerRow>(
        buf: &[u8],
        valid_len: usize,
        count: usize,
        out: &mut HashMap<u32, Vec<u16>>,
    ) {
        let header_len = core::mem::size_of::<u32>();
        let row_size = core::mem::size_of::<R>();
        let max_rows = valid_len.saturating_sub(header_len) / row_size;
        for i in 0..count.min(max_rows) {
            let ptr = unsafe { buf.as_ptr().add(header_len + i * row_size) as *const R };
            let row = unsafe { core::ptr::read_unaligned(ptr) };
            if row.state() == MIB_TCP_STATE_LISTEN {
                let port = u16::from_be((row.local_port_raw() & 0xFFFF) as u16);
                if port > 0 {
                    out.entry(row.owning_pid()).or_default().push(port);
                }
            }
        }
    }

    fn collect_tcp_ports_for_af(af: u32, out: &mut HashMap<u32, Vec<u16>>) {
        unsafe {
            let mut size: u32 = 0;
            let first = GetExtendedTcpTable(
                core::ptr::null_mut(),
                &mut size,
                0,
                af,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            );
            if first != ERROR_INSUFFICIENT_BUFFER || size < 4 {
                if first != 0 {
                    tracing::warn!(
                        af,
                        win32_error = first,
                        "GetExtendedTcpTable size query failed"
                    );
                }
                return;
            }
            let mut buf = vec![0u8; size as usize + 4096];
            let mut buf_size = buf.len() as u32;
            let mut rc = GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                &mut buf_size,
                0,
                af,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            );
            if rc == ERROR_INSUFFICIENT_BUFFER {
                buf.resize(buf_size as usize + 4096, 0);
                buf_size = buf.len() as u32;
                rc = GetExtendedTcpTable(
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    &mut buf_size,
                    0,
                    af,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                );
            }
            if rc != 0 || (buf_size as usize) < 4 {
                tracing::warn!(af, win32_error = rc, buf_size, "GetExtendedTcpTable failed");
                return;
            }
            let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            let valid_len = (buf_size as usize).min(buf.len());

            match af {
                AF_INET => parse_tcp_listener_rows::<MibTcpRowOwnerPid>(&buf, valid_len, count, out),
                AF_INET6 => {
                    parse_tcp_listener_rows::<MibTcp6RowOwnerPid>(&buf, valid_len, count, out)
                }
                _ => {}
            }
        }
    }

    fn collect_child_nodes(
        root_pid: u32,
        parent_creation_time: Option<u64>,
        strict_creation_time: bool,
        children: &HashMap<u32, Vec<ProcNode>>,
        visited: &mut HashSet<u32>,
        out: &mut Vec<DescendantNode>,
        depth: usize,
    ) {
        if !visited.insert(root_pid) {
            return;
        }
        if let Some(kids) = children.get(&root_pid) {
            for kid in kids {
                if is_console_host(&kid.name) {
                    continue;
                }
                let kid_ct = query_process_creation_time(kid.pid);
                if let Some(parent_ct) = parent_creation_time {
                    if strict_creation_time {
                        if !is_descendant_created_after_parent(parent_ct, kid_ct) {
                            tracing::debug!(
                                parent_pid = root_pid,
                                child_pid = kid.pid,
                                child_name = %kid.name,
                                parent_ct,
                                child_ct = ?kid_ct,
                                "skipping process due to creation time mismatch (possible PID reuse)"
                            );
                            continue;
                        }
                    } else if let Some(ct) = kid_ct
                        && ct < parent_ct
                    {
                        tracing::debug!(
                            parent_pid = root_pid,
                            child_pid = kid.pid,
                            child_name = %kid.name,
                            parent_ct,
                            child_ct = ct,
                            "skipping stale PID-reused process from telemetry"
                        );
                        continue;
                    }
                } else if strict_creation_time {
                    continue;
                }

                let next_parent_ct = kid_ct.or(parent_creation_time);
                collect_child_nodes(
                    kid.pid,
                    next_parent_ct,
                    strict_creation_time,
                    children,
                    visited,
                    out,
                    depth + 1,
                );
                out.push(DescendantNode {
                    pid: kid.pid,
                    name: kid.name.clone(),
                    depth: depth + 1,
                    creation_time: kid_ct,
                });
            }
        }
    }

    /// Snapshots Windows process tree and listening TCP ports once, returning `ProcessTelemetry`
    /// keyed by each requested `shell_pid`.
    pub fn probe_pane_processes(shell_pids: &[u32]) -> HashMap<u32, ProcessTelemetry> {
        let mut results = HashMap::new();
        if shell_pids.is_empty() {
            return results;
        }
        let (children, names) = snapshot_process_tree();
        let ports_by_pid = snapshot_listening_tcp_ports();

        for &shell_pid in shell_pids {
            if shell_pid == 0 {
                continue;
            }
            let shell_ct = query_process_creation_time(shell_pid);
            let mut visited = HashSet::new();
            let mut descendants = Vec::new();
            collect_child_nodes(
                shell_pid,
                shell_ct,
                false,
                &children,
                &mut visited,
                &mut descendants,
                0,
            );

            if descendants.is_empty() {
                if let Some(shell_name) = names.get(&shell_pid) {
                    let mem = query_working_set_bytes(shell_pid);
                    let ports = ports_by_pid.get(&shell_pid).cloned().unwrap_or_default();
                    results.insert(
                        shell_pid,
                        ProcessTelemetry {
                            pid: shell_pid,
                            name: shell_name.clone(),
                            memory_bytes: mem,
                            listening_ports: ports,
                            child_count: 0,
                        },
                    );
                }
                continue;
            }

            let mut total_mem = 0u64;
            let mut all_ports: Vec<u16> = ports_by_pid
                .get(&shell_pid)
                .cloned()
                .unwrap_or_default();
            let mut best: Option<ProcessCandidate> = None;

            for node in &descendants {
                let mem = query_working_set_bytes(node.pid);
                total_mem = total_mem.saturating_add(mem);
                let has_ports = if let Some(p) = ports_by_pid.get(&node.pid) {
                    all_ports.extend_from_slice(p);
                    !p.is_empty()
                } else {
                    false
                };
                let candidate = ProcessCandidate {
                    has_ports,
                    depth: node.depth,
                    memory_bytes: mem,
                    pid: node.pid,
                    name: node.name.clone(),
                };
                let better = best
                    .as_ref()
                    .is_none_or(|prev| candidate.priority_key() > prev.priority_key());
                if better {
                    best = Some(candidate);
                }
            }

            all_ports.sort_unstable();
            all_ports.dedup();
            if let Some(primary) = best {
                results.insert(
                    shell_pid,
                    ProcessTelemetry {
                        pid: primary.pid,
                        name: primary.name,
                        memory_bytes: total_mem,
                        listening_ports: all_ports,
                        child_count: descendants.len().min(u16::MAX as usize) as u16,
                    },
                );
            }
        }

        results
    }

    /// Force-terminates all verified user child/grandchild processes beneath `shell_pid` while
    /// keeping `shell_pid` itself (and `conhost.exe` / `OpenConsole.exe`) alive so the pane's
    /// shell returns cleanly to its prompt.
    ///
    /// Verifies each descendant's `GetProcessTimes` creation time against `shell_pid` (both when
    /// walking the process tree and again on the open `PROCESS_TERMINATE` handle) so an unrelated
    /// process that reused a dead parent or child PID is never terminated.
    pub fn kill_child_processes_only(shell_pid: u32) -> usize {
        if shell_pid == 0 || shell_pid == std::process::id() {
            return 0;
        }
        let Some(shell_ct) = query_process_creation_time(shell_pid) else {
            tracing::warn!(
                shell_pid,
                "cannot verify parent shell creation time; skipping child termination to prevent PID reuse"
            );
            return 0;
        };

        let (children, _) = snapshot_process_tree();
        let mut visited = HashSet::new();
        let mut descendants = Vec::new();
        // `collect_child_nodes` pushes post-order (deepest descendants first), skips conhost,
        // and enforces `child_creation_time >= parent_creation_time`.
        collect_child_nodes(
            shell_pid,
            Some(shell_ct),
            true,
            &children,
            &mut visited,
            &mut descendants,
            0,
        );

        let self_pid = std::process::id();
        let mut killed = 0usize;
        unsafe {
            for node in descendants {
                if node.pid == shell_pid || node.pid == self_pid || node.pid == 0 {
                    continue;
                }
                let Some(expected_ct) = node.creation_time else {
                    continue;
                };
                let h = OpenProcess(
                    PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    node.pid,
                );
                if h == 0 {
                    let err = GetLastError();
                    tracing::debug!(
                        pid = node.pid,
                        win32_error = err,
                        "OpenProcess failed for child termination"
                    );
                    continue;
                }
                // Re-verify creation time on the live handle to close any TOCTOU PID-reuse window.
                let live_ct = query_handle_creation_time(h, node.pid);
                if live_ct == Some(expected_ct)
                    && is_descendant_created_after_parent(shell_ct, live_ct)
                {
                    if TerminateProcess(h, 1) != 0 {
                        killed += 1;
                    } else {
                        let err = GetLastError();
                        tracing::warn!(
                            pid = node.pid,
                            win32_error = err,
                            "TerminateProcess failed for child process"
                        );
                    }
                } else {
                    tracing::warn!(
                        pid = node.pid,
                        expected_ct,
                        live_ct = ?live_ct,
                        shell_ct,
                        "skipping TerminateProcess because live creation time changed (PID reused)"
                    );
                }
                CloseHandle(h);
            }
        }
        killed
    }
}

#[cfg(not(windows))]
mod win_probe {
    use std::collections::HashMap;
    use wmux_protocol::model::ProcessTelemetry;

    pub fn probe_pane_processes(_shell_pids: &[u32]) -> HashMap<u32, ProcessTelemetry> {
        HashMap::new()
    }

    pub fn kill_child_processes_only(_shell_pid: u32) -> usize {
        0
    }
}

pub use win_probe::{kill_child_processes_only, probe_pane_processes};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_time_filter_rejects_older_and_unknown_processes_to_prevent_pid_reuse() {
        let parent_ct = 1_000_000u64;
        assert!(is_descendant_created_after_parent(parent_ct, Some(parent_ct)));
        assert!(is_descendant_created_after_parent(
            parent_ct,
            Some(parent_ct + 500)
        ));
        assert!(!is_descendant_created_after_parent(
            parent_ct,
            Some(parent_ct - 1)
        ));
        assert!(!is_descendant_created_after_parent(parent_ct, None));
    }

    #[cfg(windows)]
    #[test]
    fn windows_current_process_and_spawned_child_have_monotonic_creation_times() {
        let self_pid = std::process::id();
        let self_ct = win_probe::query_process_creation_time(self_pid)
            .expect("current process creation time must be queryable");
        assert!(self_ct > 0);

        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .expect("spawn child cmd.exe");
        let child_pid = child.id();
        let child_ct = win_probe::query_process_creation_time(child_pid);
        let _ = child.kill();
        let _ = child.wait();

        assert!(
            is_descendant_created_after_parent(self_ct, child_ct),
            "spawned child creation time ({child_ct:?}) must be >= parent ({self_ct})"
        );
    }
}
