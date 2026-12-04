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
