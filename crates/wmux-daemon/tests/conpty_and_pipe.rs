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
