use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::ClientOptions;
use wmux_daemon::notify::NoopNotifier;
use wmux_daemon::pipe_server::spawn_pipe_server;
use wmux_daemon::pty::{ConPtyBackend, PtyBackend, PtyEvent, PtySpawnRequest};
use wmux_daemon::state::{DaemonConfig, DaemonService};
use wmux_protocol::ipc::{
    ClientEnvelope, ClientRequest, FrameDecoder, ServerMessage, ServerResponse, encode_frame,
};
use wmux_protocol::model::{PaneId, ShellProfile, TabId, WorkspaceId};

#[tokio::test]
async fn real_conpty_injects_wmux_env_and_streams_output_until_exit() {
    let backend = ConPtyBackend::new();
    let pane_id = PaneId::new();
    let req = PtySpawnRequest {
        workspace_id: WorkspaceId::new(),
        tab_id: TabId::new(),
        pane_id,
        pipe_name: r"\\.\pipe\wmux-conpty-test".to_string(),
        shell: ShellProfile {
            id: "cmd".to_string(),
            name: "CMD".to_string(),
            program: "cmd.exe".to_string(),
            args: vec!["/C".to_string(), "echo WMUX_OK:%WMUX_PANE_ID%".to_string()],
            env: Vec::new(),
        },
        cwd: None,
        cols: 80,
        rows: 24,
    };

    let (handle, mut rx) = backend.spawn(req).unwrap();
    let mut engine = wmux_daemon::terminal::TerminalEngine::new(pane_id, 100, 30);
    handle.resize(100, 30).unwrap();

    let mut exit_code = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
            Ok(Some(PtyEvent::Output(chunk))) => {
                for sig in engine.feed(&chunk) {
                    if let wmux_daemon::terminal::TerminalSignal::PtyWrite(reply) = sig {
                        handle.write(reply.as_bytes()).unwrap();
                    }
                }
            }
            Ok(Some(PtyEvent::Exited(code))) => {
                exit_code = code;
                break;
            }
            Ok(None) | Err(_) => break,
        }
    }

    let text = engine.capture_text(Some(50));
    let expected = format!("WMUX_OK:{pane_id}");
    assert!(
        text.contains(&expected),
        "expected {expected:?} in ConPTY captured output: {text:?}"
    );
    assert_eq!(exit_code, Some(0));
}

#[tokio::test]
async fn named_pipe_server_handles_ping_and_shutdown_over_real_windows_pipe() {
    let dir = TempDir::new().unwrap();
    let pipe_name = format!(r"\\.\pipe\wmux-test-{}", uuid::Uuid::new_v4());
    let service = DaemonService::new(
        DaemonConfig {
            pipe_name: pipe_name.clone(),
            snapshot_path: dir.path().join("snapshot.json"),
            shells: vec![ShellProfile::default_windows()],
        },
        Arc::new(ConPtyBackend::new()),
        Arc::new(NoopNotifier),
    );

    let server_handle = spawn_pipe_server(pipe_name.clone(), service.clone()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut client = ClientOptions::new().open(&pipe_name).unwrap();
    let ping = ClientEnvelope {
        request_id: 7,
        request: ClientRequest::Ping,
    };
    client.write_all(&encode_frame(&ping).unwrap()).await.unwrap();

    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 4096];
    let resp = loop {
        let n = client.read(&mut buf).await.unwrap();
        assert!(n > 0);
        decoder.push(&buf[..n]);
        if let Some(msg) = decoder.try_decode::<ServerMessage>().unwrap() {
            break msg;
        }
    };
    assert_eq!(
        resp,
        ServerMessage::Response {
            request_id: 7,
            response: ServerResponse::Pong,
        }
    );

    let shutdown = ClientEnvelope {
        request_id: 8,
        request: ClientRequest::ShutdownDaemon,
    };
    client
        .write_all(&encode_frame(&shutdown).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), server_handle)
        .await
        .unwrap()
        .unwrap();
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const WAIT_OBJECT_0: u32 = 0;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> isize;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn CloseHandle(h_object: isize) -> i32;
    }
    unsafe {
        let h = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h == 0 {
            return false;
        }
        let res = WaitForSingleObject(h, 0);
        CloseHandle(h);
        res != WAIT_OBJECT_0
    }
}

#[cfg(windows)]
#[tokio::test]
async fn killing_pty_terminates_both_shell_and_grandchild_background_processes() {
    let backend = ConPtyBackend::new();
    let pane_id = PaneId::new();
    let req = PtySpawnRequest {
        workspace_id: WorkspaceId::new(),
        tab_id: TabId::new(),
        pane_id,
        pipe_name: r"\\.\pipe\wmux-conpty-tree-test".to_string(),
        shell: ShellProfile {
            id: "powershell".to_string(),
            name: "PowerShell".to_string(),
            program: "powershell.exe".to_string(),
            args: vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-Command".to_string(),
                "$p = Start-Process -FilePath ping.exe -ArgumentList '-n','120','127.0.0.1' -WindowStyle Hidden -PassThru; Write-Output ('GRANDCHILD_PID:' + $p.Id); Start-Sleep -Seconds 120".to_string(),
            ],
            env: Vec::new(),
        },
        cwd: None,
        cols: 100,
        rows: 30,
    };

    let (handle, mut rx) = backend.spawn(req).unwrap();
    let mut engine = wmux_daemon::terminal::TerminalEngine::new(pane_id, 100, 30);

    let mut grandchild_pid: Option<u32> = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && grandchild_pid.is_none() {
        match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
            Ok(Some(PtyEvent::Output(chunk))) => {
                for sig in engine.feed(&chunk) {
                    if let wmux_daemon::terminal::TerminalSignal::PtyWrite(reply) = sig {
                        let _ = handle.write(reply.as_bytes());
                    }
                }
                let captured = engine.capture_text(Some(30));
                for line in captured.lines() {
                    if let Some(rest) = line.trim().strip_prefix("GRANDCHILD_PID:")
                        && let Ok(pid) = rest.trim().parse::<u32>()
                    {
                        grandchild_pid = Some(pid);
                        break;
                    }
                }
            }
            _ => break,
        }
    }

    let pid = grandchild_pid.expect("expected PowerShell to spawn grandchild ping.exe and print PID");
    assert!(is_pid_alive(pid), "grandchild ping.exe ({pid}) should be running before kill()");

    handle.kill().unwrap();

    let wait_dead = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while tokio::time::Instant::now() < wait_dead && is_pid_alive(pid) {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    assert!(
        !is_pid_alive(pid),
        "grandchild process ({pid}) must be terminated when PTY / daemon shuts down"
    );
}

#[tokio::test]
async fn cmd_shell_integration_emits_osc9_cwd_preserves_bang_and_reports_osc133_exit_code() {
    use wmux_daemon::shells::{CMD_OSC9_PROMPT, WSL_PROMPT_COMMAND, WSL_WSLENV, detect_shells};
    use wmux_daemon::terminal::{TerminalEngine, TerminalSignal};

    // 1. Verify detected CMD profile uses non-invasive PROMPT without `/V:ON`, and WSL constants.
    let shells = detect_shells();
    let cmd_profile = shells
        .iter()
        .find(|s| s.id == "cmd")
        .expect("cmd profile must be detected")
        .clone();
    assert!(
        !cmd_profile.args.iter().any(|a| a.eq_ignore_ascii_case("/V:ON")),
        "cmd profile must NOT pass /V:ON"
    );
    assert!(
        cmd_profile
            .env
            .iter()
            .any(|(k, v)| k == "PROMPT" && v == CMD_OSC9_PROMPT),
        "cmd profile must configure PROMPT with OSC 9;9"
    );
    assert!(WSL_PROMPT_COMMAND.contains("133;D;"));
    assert!(WSL_PROMPT_COMMAND.contains("wslpath -w"));
    assert!(WSL_WSLENV.contains("PROMPT_COMMAND/u"));

    // 2. Verify OSC 7 Linux path and Windows /mnt path parsing in TerminalEngine.
    let mut osc_engine = TerminalEngine::new(PaneId::new(), 80, 24);
    let linux_sigs = osc_engine.feed(b"\x1b]7;file:///home/dev/repo\x07");
    assert!(linux_sigs.iter().any(|s| matches!(
        s,
        TerminalSignal::CwdChanged(p) if p == "/home/dev/repo"
    )));
    let mnt_sigs = osc_engine.feed(b"\x1b]7;file:///E:/Projects/wmux\x07");
    assert!(mnt_sigs.iter().any(|s| matches!(
        s,
        TerminalSignal::CwdChanged(p) if p == r"E:\Projects\wmux"
    )));

    // 3. Real Windows ConPTY CMD test: verify OSC 9;9 CWD, literal `!`, and OSC 133;D exit code!
    let tmp = TempDir::new().unwrap();
    let sub = tmp.path().join("sub_dir");
    std::fs::create_dir_all(&sub).unwrap();

    let backend = ConPtyBackend::new();
    let pane_id = PaneId::new();
    let req = PtySpawnRequest {
        workspace_id: WorkspaceId::new(),
        tab_id: TabId::new(),
        pane_id,
        pipe_name: r"\\.\pipe\wmux-test-cmd-osc".to_string(),
        shell: cmd_profile,
        cwd: Some(tmp.path().to_string_lossy().into_owned()),
        cols: 120,
        rows: 30,
    };
    let (handle, mut rx) = backend.spawn(req).unwrap();
    let mut engine = TerminalEngine::new(pane_id, 120, 30);

    // Give cmd.exe a moment to display initial prompt, then run cd + echo with `!` + exit code 7 sentinel.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let cmd_input = "cd sub_dir\r\necho BANG_TEST:hello!world\r\ncmd /c exit 7 & <nul call set /p =%WMUX_ESC%]133;D;^%ERRORLEVEL^%%WMUX_ESC%\\\r\n";
    handle.write(cmd_input.as_bytes()).unwrap();

    let mut saw_sub_cwd = false;
    let mut saw_bang_literal = false;
    let mut saw_exit_7 = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline && !(saw_sub_cwd && saw_bang_literal && saw_exit_7)
    {
        match tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await {
            Ok(Some(PtyEvent::Output(chunk))) => {
                for sig in engine.feed(&chunk) {
                    match sig {
                        TerminalSignal::PtyWrite(reply) => {
                            let _ = handle.write(reply.as_bytes());
                        }
                        TerminalSignal::CwdChanged(cwd) => {
                            if cwd.to_ascii_lowercase().ends_with("sub_dir") {
                                saw_sub_cwd = true;
                            }
                        }
                        TerminalSignal::CommandFinished { exit_code: Some(7) } => {
                            saw_exit_7 = true;
                        }
                        _ => {}
                    }
                }
                if engine.capture_text(Some(30)).contains("BANG_TEST:hello!world") {
                    saw_bang_literal = true;
                }
            }
            Ok(None) => break,
            _ => {}
        }
    }

    let _ = handle.kill();
    assert!(saw_sub_cwd, "expected CMD OSC 9;9 to report CWD change to sub_dir");
    assert!(
        saw_bang_literal,
        "expected literal `!` to be preserved in CMD without /V:ON"
    );
    assert!(
        saw_exit_7,
        "expected wrapped CMD completion command to emit OSC 133;D;7"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn process_probe_detects_listening_port_and_force_kill_preserves_shell() {
    use wmux_daemon::process_probe::{kill_child_processes_only, probe_pane_processes};
    use wmux_daemon::terminal::{TerminalEngine, TerminalSignal};

    // Pick a guaranteed free ephemeral port, then drop the probe socket so PowerShell can bind it.
    let port = {
        let sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        sock.local_addr().unwrap().port()
    };

    let backend = ConPtyBackend::new();
    let pane_id = PaneId::new();
    let req = PtySpawnRequest {
        workspace_id: WorkspaceId::new(),
        tab_id: TabId::new(),
        pane_id,
        pipe_name: r"\\.\pipe\wmux-probe-test".to_string(),
        shell: ShellProfile {
            id: "cmd".to_string(),
            name: "CMD".to_string(),
            program: "cmd.exe".to_string(),
            args: Vec::new(),
            env: Vec::new(),
        },
        cwd: None,
        cols: 120,
        rows: 30,
    };

    let (handle, mut rx) = backend.spawn(req).unwrap();
    let shell_pid = handle.shell_pid().expect("ConPTY handle must expose shell_pid");
    let mut engine = TerminalEngine::new(pane_id, 120, 30);

    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    // Launch a child PowerShell that binds `127.0.0.1:port` until force-killed.
    let listen_cmd = format!(
        "powershell.exe -NoLogo -NoProfile -Command $l=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,{port});$l.Start();Write-Output ('PORT'+'READY');Start-Sleep 60\r\n"
    );
    handle.write(listen_cmd.as_bytes()).unwrap();

    let mut ready = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && !ready {
        if let Ok(Some(PtyEvent::Output(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(250), rx.recv()).await
        {
            for sig in engine.feed(&chunk) {
                if let TerminalSignal::PtyWrite(reply) = sig {
                    let _ = handle.write(reply.as_bytes());
                }
            }
            if engine.capture_text(Some(30)).contains("PORTREADY") {
                ready = true;
            }
        }
    }
    assert!(
        ready,
        "child TCP listener did not become ready; screen:\n{}",
        engine.capture_text(Some(30))
    );

    let probed = probe_pane_processes(&[shell_pid]);
    let telemetry = probed
        .get(&shell_pid)
        .expect("expected telemetry for active shell_pid");
    assert_ne!(telemetry.pid, shell_pid, "should report child process PID");
    assert!(
        telemetry.memory_bytes > 0,
        "expected non-zero working set memory"
    );
    assert!(
        telemetry.listening_ports.contains(&port),
        "expected listening port {port} in {:?}",
        telemetry.listening_ports
    );

    // Force-kill ONLY child processes; the parent shell must stay alive and execute a follow-up command.
    let killed = kill_child_processes_only(shell_pid);
    assert!(killed >= 1, "expected at least one child process killed");
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert!(
        is_pid_alive(shell_pid),
        "parent shell_pid ({shell_pid}) must survive kill_child_processes_only"
    );

    handle.write(b"echo SHELL_STILL_ALIVE\r\n").unwrap();
    let mut shell_alive_output = false;
    let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline2 && !shell_alive_output {
        if let Ok(Some(PtyEvent::Output(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(250), rx.recv()).await
        {
            for sig in engine.feed(&chunk) {
                if let TerminalSignal::PtyWrite(reply) = sig {
                    let _ = handle.write(reply.as_bytes());
                }
            }
            if engine.capture_text(Some(30)).contains("SHELL_STILL_ALIVE") {
                shell_alive_output = true;
            }
        }
    }
    let _ = handle.kill();
    assert!(
        shell_alive_output,
        "parent shell must remain responsive after force-killing child process tree"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_powershell_conpty_creates_blocks_and_isolates_prompt_row() {
    use wmux_daemon::blocks::BlockStore;
    use wmux_daemon::shells::detect_shells;
    use wmux_daemon::terminal::{TerminalEngine, TerminalSignal};

    let ps_profile = detect_shells()
        .into_iter()
        .find(|s| s.id == "powershell")
        .expect("Windows PowerShell profile must be detected");

    let backend = ConPtyBackend::new();
    let pane_id = PaneId::new();
    let (handle, mut rx) = backend
        .spawn(PtySpawnRequest {
            workspace_id: WorkspaceId::new(),
            tab_id: TabId::new(),
            pane_id,
            pipe_name: r"\\.\pipe\wmux-test-ps-blocks".to_string(),
            shell: ps_profile,
            cwd: None,
            cols: 120,
            rows: 30,
        })
        .unwrap();

    let mut engine = TerminalEngine::new(pane_id, 120, 30);
    let mut blocks = BlockStore::new(pane_id, "powershell");
    let mut all_signals: Vec<String> = Vec::new();

    // Wait for initial prompt to settle.
    let init_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
    while tokio::time::Instant::now() < init_deadline {
        if let Ok(Some(PtyEvent::Output(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(250), rx.recv()).await
        {
            let sigs = engine.feed_with_hook(&chunk, |term, sig| {
                let _ = blocks.on_signal(term, sig, None);
            });
            for s in sigs {
                if let TerminalSignal::PtyWrite(reply) = &s {
                    let _ = handle.write(reply.as_bytes());
                }
                all_signals.push(format!("{s:?}"));
            }
            if engine.capture_text(Some(30)).contains("PS ") {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                break;
            }
        }
    }

    // Send 1st command and wait for completion + next prompt (`OSC 133;B`).
    let cmd1 = b"Write-Output 'WMUX_BLOCK_LINE_1'; Write-Output 'WMUX_BLOCK_LINE_2'\r";
    let _ = blocks.on_user_input(&engine, cmd1, None);
    handle.write(cmd1).unwrap();

    let mut prompt_ready_after_1 = false;
    let cmd1_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
    while tokio::time::Instant::now() < cmd1_deadline {
        if let Ok(Some(PtyEvent::Output(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(250), rx.recv()).await
        {
            let sigs = engine.feed_with_hook(&chunk, |term, sig| {
                let _ = blocks.on_signal(term, sig, None);
            });
            for s in sigs {
                if let TerminalSignal::PtyWrite(reply) = &s {
                    let _ = handle.write(reply.as_bytes());
                }
                if matches!(s, TerminalSignal::CommandInputStarted) && !blocks.all_blocks().is_empty() {
                    prompt_ready_after_1 = true;
                }
                all_signals.push(format!("{s:?}"));
            }
            if prompt_ready_after_1 {
                break;
            }
        }
    }

    // Send 2nd command and wait for completion + next prompt (`OSC 133;B`).
    let cmd2 = b"Write-Output 'WMUX_SECOND_BLOCK'\r";
    let _ = blocks.on_user_input(&engine, cmd2, None);
    handle.write(cmd2).unwrap();

    let mut prompt_ready_after_2 = false;
    let cmd2_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
    while tokio::time::Instant::now() < cmd2_deadline {
        if let Ok(Some(PtyEvent::Output(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(250), rx.recv()).await
        {
            let sigs = engine.feed_with_hook(&chunk, |term, sig| {
                let _ = blocks.on_signal(term, sig, None);
            });
            for s in sigs {
                if let TerminalSignal::PtyWrite(reply) = &s {
                    let _ = handle.write(reply.as_bytes());
                }
                if matches!(s, TerminalSignal::CommandInputStarted) && blocks.all_blocks().len() >= 2 {
                    prompt_ready_after_2 = true;
                }
                all_signals.push(format!("{s:?}"));
            }
            if prompt_ready_after_2 {
                break;
            }
        }
    }

    let active_row = blocks.compute_active_start_row(&engine);
    let cursor_row = engine.grid_cursor_line();
    let completed = blocks.all_blocks();
    let prompt_line_text = engine
        .extract_grid_line_text(cursor_row)
        .unwrap_or_default();
    let _ = handle.kill();

    assert!(
        completed.len() >= 2,
        "expected 2 completed blocks from Windows PowerShell, got {}; signals={all_signals:?}",
        completed.len()
    );
    let b1_body = completed[0]
        .lines
        .iter()
        .map(|l| l.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        b1_body.contains("WMUX_BLOCK_LINE_1") && b1_body.contains("WMUX_BLOCK_LINE_2"),
        "expected 1st command output in block 1 body, got: {b1_body:?}"
    );
    let b2_body = completed[1]
        .lines
        .iter()
        .map(|l| l.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        b2_body.contains("WMUX_SECOND_BLOCK") && !b2_body.contains("WMUX_BLOCK_LINE_1"),
        "expected isolated 2nd command output in block 2 body, got: {b2_body:?}"
    );
    assert_eq!(
        active_row,
        Some(cursor_row as u16),
        "idle prompt dock must start strictly on the current prompt row (cursor_row={cursor_row}), not include previous output"
    );
    assert!(
        prompt_line_text.trim_start().starts_with("PS ")
            && !prompt_line_text.contains("WMUX_SECOND_BLOCK"),
        "expected clean prompt line at active_start_row, got: {prompt_line_text:?}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn git_bash_repeated_and_space_prefixed_commands_always_emit_osc133_d_and_close_blocks() {
    use wmux_daemon::blocks::BlockStore;
    use wmux_daemon::shells::detect_shells;
    use wmux_daemon::terminal::{TerminalEngine, TerminalSignal};
    use wmux_protocol::model::BlockState;

    let Some(bash_profile) = detect_shells().into_iter().find(|s| s.id == "git-bash") else {
        eprintln!("skipping git_bash test: Git Bash not installed on this machine");
        return;
    };

    let backend = ConPtyBackend::new();
    let pane_id = PaneId::new();
    let (handle, mut rx) = backend
        .spawn(PtySpawnRequest {
            workspace_id: WorkspaceId::new(),
            tab_id: TabId::new(),
            pane_id,
            pipe_name: r"\\.\pipe\wmux-test-gitbash-blocks".to_string(),
            shell: bash_profile,
            cwd: None,
            cols: 120,
            rows: 30,
        })
        .unwrap();

    let mut engine = TerminalEngine::new(pane_id, 120, 30);
    let mut blocks = BlockStore::new(pane_id, "git-bash");

    async fn pump_until<F>(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<PtyEvent>,
        handle: &dyn wmux_daemon::pty::PtyHandle,
        engine: &mut TerminalEngine,
        blocks: &mut BlockStore,
        timeout: std::time::Duration,
        mut done: F,
    ) -> bool
    where
        F: FnMut(&TerminalEngine, &BlockStore) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if done(engine, blocks) {
                return true;
            }
            if let Ok(Some(PtyEvent::Output(chunk))) =
                tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
            {
                let sigs = engine.feed_with_hook(&chunk, |term, sig| {
                    let _ = blocks.on_signal(term, sig, None);
                });
                for s in sigs {
                    if let TerminalSignal::PtyWrite(reply) = s {
                        let _ = handle.write(reply.as_bytes());
                    }
                }
            }
        }
        done(engine, blocks)
    }

    // Wait for initial prompt (`133;A/B`).
    let init_ok = pump_until(
        &mut rx,
        handle.as_ref(),
        &mut engine,
        &mut blocks,
        std::time::Duration::from_secs(10),
        |term, store| {
            store.compute_active_start_row(term).is_some()
                && term.capture_text(Some(30)).contains('$')
        },
    )
    .await;
    assert!(
        init_ok,
        "Git Bash initial prompt did not settle; screen:\n{}",
        engine.capture_text(Some(30))
    );
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // Enable HISTCONTROL=ignoreboth (both ignoredups and ignorespace).
    handle.write(b"HISTCONTROL=ignoreboth\r").unwrap();
    assert!(
        pump_until(
            &mut rx,
            handle.as_ref(),
            &mut engine,
            &mut blocks,
            std::time::Duration::from_secs(6),
            |_, store| !store.all_blocks().is_empty() && store.active_summary().is_none(),
        )
        .await,
        "HISTCONTROL=ignoreboth block did not close"
    );

    // 1st execution of `echo WMUX_DUP_OK`.
    handle.write(b"echo WMUX_DUP_OK\r").unwrap();
    assert!(
        pump_until(
            &mut rx,
            handle.as_ref(),
            &mut engine,
            &mut blocks,
            std::time::Duration::from_secs(6),
            |_, store| store.all_blocks().len() >= 2 && store.active_summary().is_none(),
        )
        .await,
        "1st `echo WMUX_DUP_OK` block did not close"
    );

    // 2nd IDENTICAL execution of `echo WMUX_DUP_OK` (previously stuck Running forever!).
    handle.write(b"echo WMUX_DUP_OK\r").unwrap();
    assert!(
        pump_until(
            &mut rx,
            handle.as_ref(),
            &mut engine,
            &mut blocks,
            std::time::Duration::from_secs(6),
            |_, store| store.all_blocks().len() >= 3 && store.active_summary().is_none(),
        )
        .await,
        "repeated `echo WMUX_DUP_OK` must emit OSC 133;D and close block"
    );

    // Space-prefixed command under `HISTCONTROL=ignoreboth` (previously stuck Running forever!).
    handle.write(b" echo WMUX_SPACED_OK\r").unwrap();
    assert!(
        pump_until(
            &mut rx,
            handle.as_ref(),
            &mut engine,
            &mut blocks,
            std::time::Duration::from_secs(6),
            |_, store| store.all_blocks().len() >= 4 && store.active_summary().is_none(),
        )
        .await,
        "space-prefixed command must emit OSC 133;D and close block"
    );

    // Non-zero exit code command.
    handle.write(b"(exit 7)\r").unwrap();
    assert!(
        pump_until(
            &mut rx,
            handle.as_ref(),
            &mut engine,
            &mut blocks,
            std::time::Duration::from_secs(6),
            |_, store| store.all_blocks().len() >= 5 && store.active_summary().is_none(),
        )
        .await,
        "`(exit 7)` must close block with exit code 7"
    );

    let completed = blocks.all_blocks();
    let active = blocks.active_summary();
    let _ = handle.kill();

    assert!(active.is_none(), "no block should remain stuck Running");
    assert_eq!(completed.len(), 5);
    assert_eq!(completed[1].summary.state, BlockState::Completed { exit_code: Some(0) });
    assert_eq!(completed[2].summary.state, BlockState::Completed { exit_code: Some(0) });
    assert!(completed[2].plain_output().contains("WMUX_DUP_OK"));
    assert_eq!(completed[3].summary.state, BlockState::Completed { exit_code: Some(0) });
    assert!(completed[3].plain_output().contains("WMUX_SPACED_OK"));
    assert_eq!(completed[4].summary.state, BlockState::Completed { exit_code: Some(7) });
}

#[cfg(windows)]
#[tokio::test]
async fn windows_powershell_prompt_hook_self_heals_after_prompt_redefinition() {
    use wmux_daemon::blocks::BlockStore;
    use wmux_daemon::shells::detect_shells;
    use wmux_daemon::terminal::{TerminalEngine, TerminalSignal};
    use wmux_protocol::model::BlockState;

    let ps_profile = detect_shells()
        .into_iter()
        .find(|s| s.id == "powershell")
        .expect("Windows PowerShell profile must be detected");

    let backend = ConPtyBackend::new();
    let pane_id = PaneId::new();
    let (handle, mut rx) = backend
        .spawn(PtySpawnRequest {
            workspace_id: WorkspaceId::new(),
            tab_id: TabId::new(),
            pane_id,
            pipe_name: r"\\.\pipe\wmux-test-ps-selfheal".to_string(),
            shell: ps_profile,
            cwd: None,
            cols: 120,
            rows: 30,
        })
        .unwrap();

    let mut engine = TerminalEngine::new(pane_id, 120, 30);
    let mut blocks = BlockStore::new(pane_id, "powershell");

    // Wait for initial prompt.
    let init_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < init_deadline {
        if let Ok(Some(PtyEvent::Output(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
        {
            let sigs = engine.feed_with_hook(&chunk, |term, sig| {
                let _ = blocks.on_signal(term, sig, None);
            });
            for s in sigs {
                if let TerminalSignal::PtyWrite(reply) = s {
                    let _ = handle.write(reply.as_bytes());
                }
            }
            if engine.capture_text(Some(30)).contains("PS ") {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                break;
            }
        }
    }

    // Simulate oh-my-posh / starship completely replacing `function global:prompt` mid-session.
    // Concatenate the string literal so the echoed input doesn't prematurely match `CUSTOM_PROMPT>`.
    handle
        .write(b"function global:prompt { ('CUSTOM' + '_PROMPT> ') }\r")
        .unwrap();
    let redefine_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < redefine_deadline {
        if let Ok(Some(PtyEvent::Output(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
        {
            let sigs = engine.feed_with_hook(&chunk, |term, sig| {
                let _ = blocks.on_signal(term, sig, None);
            });
            for s in sigs {
                if let TerminalSignal::PtyWrite(reply) = s {
                    let _ = handle.write(reply.as_bytes());
                }
            }
            if engine.capture_text(Some(30)).contains("CUSTOM_PROMPT>")
                && blocks.active_summary().is_none()
            {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                break;
            }
        }
    }

    // Next command runs under the self-healed prompt wrapper and must close with exit code 0!
    assert!(
        blocks.active_summary().is_none(),
        "redefinition command block should already be closed by ReadLine self-heal; screen:\n{}",
        engine.capture_text(Some(30))
    );
    handle.write(b"Write-Output ('WMUX_' + 'AFTER_REDEF')\r").unwrap();
    let mut healed_ok = false;
    let cmd_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
    while tokio::time::Instant::now() < cmd_deadline {
        if let Ok(Some(PtyEvent::Output(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
        {
            let sigs = engine.feed_with_hook(&chunk, |term, sig| {
                let _ = blocks.on_signal(term, sig, None);
            });
            for s in sigs {
                if let TerminalSignal::PtyWrite(reply) = s {
                    let _ = handle.write(reply.as_bytes());
                }
            }
            if blocks.active_summary().is_none()
                && blocks.all_blocks().iter().any(|b| {
                    b.summary.command.contains("AFTER_REDEF")
                        && b.plain_output().contains("WMUX_AFTER_REDEF")
                })
            {
                healed_ok = true;
                break;
            }
        }
    }

    let completed = blocks.all_blocks();
    let _ = handle.kill();

    assert!(
        healed_ok,
        "PowerShell prompt hook must self-heal after `function global:prompt` redefinition; blocks={completed:?}"
    );
    let last = completed
        .iter()
        .find(|b| b.summary.command.contains("AFTER_REDEF"))
        .expect("healed block must exist");
    assert_eq!(last.summary.state, BlockState::Completed { exit_code: Some(0) });
}

#[cfg(windows)]
#[tokio::test]
async fn windows_powershell_conpty_tracks_cwd_across_cd_custom_prompt_special_chars_and_output() {
    use wmux_daemon::shells::detect_shells;
    use wmux_daemon::terminal::{TerminalEngine, TerminalSignal};

    let ps_profile = detect_shells()
        .into_iter()
        .find(|s| s.id == "powershell")
        .expect("Windows PowerShell profile must be detected");

    let tmp = TempDir::new().unwrap();
    let dir_plain = tmp.path().join("plain_dir");
    let dir_special = tmp.path().join("space 中文 100%20 dir");
    let dir_other = tmp.path().join("other_dir");
    std::fs::create_dir_all(&dir_plain).unwrap();
    std::fs::create_dir_all(&dir_special).unwrap();
    std::fs::create_dir_all(&dir_other).unwrap();

    let backend = ConPtyBackend::new();
    let pane_id = PaneId::new();
    let (handle, mut rx) = backend
        .spawn(PtySpawnRequest {
            workspace_id: WorkspaceId::new(),
            tab_id: TabId::new(),
            pane_id,
            pipe_name: r"\\.\pipe\wmux-test-ps-cwd".to_string(),
            shell: ps_profile,
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            cols: 120,
            rows: 30,
        })
        .unwrap();

    let mut engine = TerminalEngine::new(pane_id, 120, 30);
    engine.set_initial_cwd(Some(tmp.path().to_string_lossy().into_owned()));

    async fn pump_until_cwd_or_text<F>(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<PtyEvent>,
        handle: &dyn wmux_daemon::pty::PtyHandle,
        engine: &mut TerminalEngine,
        timeout: std::time::Duration,
        mut done: F,
    ) -> (bool, Vec<TerminalSignal>)
    where
        F: FnMut(&TerminalEngine) -> bool,
    {
        let mut collected = Vec::new();
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if done(engine) {
                return (true, collected);
            }
            if let Ok(Some(PtyEvent::Output(chunk))) =
                tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
            {
                let sigs = engine.feed(&chunk);
                for s in &sigs {
                    if let TerminalSignal::PtyWrite(reply) = s {
                        let _ = handle.write(reply.as_bytes());
                    }
                }
                collected.extend(sigs);
            }
        }
        (done(engine), collected)
    }

    // 1. Wait for initial prompt.
    let (init_ok, init_sigs) = pump_until_cwd_or_text(
        &mut rx,
        handle.as_ref(),
        &mut engine,
        std::time::Duration::from_secs(6),
        |term| term.capture_text(Some(30)).contains("PS "),
    )
    .await;
    assert!(init_ok, "PowerShell initial prompt did not appear; sigs={init_sigs:?}");
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // 2. Redefine prompt to a custom pathless prompt (like starship/oh-my-posh without full Windows path)
    //    so CWD tracking MUST rely on OSC 7 / OSC 9;9, not `PS X:\path>` scraping.
    handle
        .write(b"function global:prompt { ('STARSHIP_' + 'PROMPT> ') }\r")
        .unwrap();
    let (redef_ok, _) = pump_until_cwd_or_text(
        &mut rx,
        handle.as_ref(),
        &mut engine,
        std::time::Duration::from_secs(5),
        |term| term.capture_text(Some(30)).contains("STARSHIP_PROMPT>"),
    )
    .await;
    assert!(redef_ok, "custom prompt did not appear");
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // 3. `cd` into plain_dir and verify `engine.cwd()` updates via OSC even under custom prompt.
    let cd_plain = format!("Set-Location -LiteralPath '{}'\r", dir_plain.display());
    handle.write(cd_plain.as_bytes()).unwrap();
    let expected_plain = dir_plain.to_string_lossy().into_owned();
    let (plain_ok, plain_sigs) = pump_until_cwd_or_text(
        &mut rx,
        handle.as_ref(),
        &mut engine,
        std::time::Duration::from_secs(6),
        |term| {
            term.cwd()
                .is_some_and(|c| c.eq_ignore_ascii_case(&expected_plain))
        },
    )
    .await;
    assert!(
        plain_ok,
        "expected cwd {expected_plain:?} after cd under custom prompt, got {:?}; sigs={plain_sigs:?}; screen:\n{}",
        engine.cwd(),
        engine.capture_text(Some(30))
    );

    // 4. `cd` into directory with spaces, Chinese characters, and literal `%20`.
    let cd_special = format!("Set-Location -LiteralPath '{}'\r", dir_special.display());
    handle.write(cd_special.as_bytes()).unwrap();
    let expected_special = dir_special.to_string_lossy().into_owned();
    let (special_ok, special_sigs) = pump_until_cwd_or_text(
        &mut rx,
        handle.as_ref(),
        &mut engine,
        std::time::Duration::from_secs(6),
        |term| {
            term.cwd()
                .is_some_and(|c| c.eq_ignore_ascii_case(&expected_special))
        },
    )
    .await;
    assert!(
        special_ok,
        "expected cwd {expected_special:?} after cd into special-chars dir, got {:?}; sigs={special_sigs:?}",
        engine.cwd()
    );

    // 5. Command printing a fake prompt-like line for `dir_other` MUST NOT overwrite `engine.cwd()`.
    let fake_out = format!(
        "Write-Host -NoNewline ('{}> fake output'); Start-Sleep -Milliseconds 150; Write-Host ' DONE_FAKE'\r",
        dir_other.display()
    );
    handle.write(fake_out.as_bytes()).unwrap();
    let (done_fake, fake_sigs) = pump_until_cwd_or_text(
        &mut rx,
        handle.as_ref(),
        &mut engine,
        std::time::Duration::from_secs(6),
        |term| term.capture_text(Some(30)).contains("DONE_FAKE"),
    )
    .await;
    let _ = handle.kill();

    assert!(done_fake, "fake output command did not complete");
    let expected_other = dir_other.to_string_lossy().into_owned();
    assert!(
        !fake_sigs.iter().any(|s| matches!(
            s,
            TerminalSignal::CwdChanged(c) if c.eq_ignore_ascii_case(&expected_other)
        )),
        "command output resembling a Windows prompt must NOT trigger false CwdChanged({expected_other:?}); sigs={fake_sigs:?}"
    );
    assert!(
        engine
            .cwd()
            .is_some_and(|c| c.eq_ignore_ascii_case(&expected_special)),
        "cwd must remain {expected_special:?} after command output, got {:?}",
        engine.cwd()
    );
}
