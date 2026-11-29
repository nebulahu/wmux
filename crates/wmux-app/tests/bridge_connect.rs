use std::time::Duration;
use wmux_app::ui::bridge::{DaemonBridge, DaemonUpdate};
use wmux_cli::client::DaemonClient;
use wmux_protocol::ipc::{ClientKind, ClientRequest};

#[tokio::test]
async fn gui_bridge_connects_auto_creates_workspace_and_receives_initial_screen() {
    let pipe = format!(r"\\.\pipe\wmux-bridge-test-{}", std::process::id());
    // SAFETY: isolated test binary process.
    unsafe {
        std::env::set_var("WMUX_PIPE", &pipe);
    }

    // Spawn the built debug wmuxd binary alongside target/debug/wmuxd.exe
    let daemon_exe = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("debug")
        .join("wmuxd.exe");
    assert!(
        daemon_exe.exists(),
        "build wmuxd first: {}",
        daemon_exe.display()
    );

    let mut child = std::process::Command::new(&daemon_exe)
        .env("WMUX_PIPE", &pipe)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn wmuxd");

    tokio::time::sleep(Duration::from_millis(300)).await;

    let (_bridge, mut rx) = DaemonBridge::start(None, None, None).expect("start bridge");

    let mut saw_connected = false;
    let mut saw_screen = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline && (!saw_connected || !saw_screen) {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Some(DaemonUpdate::Connected { state, shells })) => {
                assert!(!shells.is_empty(), "expected detected shells");
                assert!(
                    !state.workspaces.is_empty(),
                    "expected at least one workspace after Connected"
                );
                assert!(
                    !state.panes.is_empty(),
                    "expected at least one pane after Connected"
                );
                saw_connected = true;
            }
            Ok(Some(DaemonUpdate::ScreenUpdated(_))) => {
                saw_screen = true;
            }
            Ok(Some(DaemonUpdate::Disconnected(msg))) => {
                panic!("bridge disconnected unexpectedly: {msg}");
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("bridge channel closed"),
            Err(_) => break,
        }
    }

    // Cleanly stop daemon
    if let Ok(cli) = DaemonClient::connect_existing(Some(pipe), ClientKind::Cli, false).await {
        let _ = cli.request(ClientRequest::ShutdownDaemon).await;
    }
    let _ = child.kill();
    let _ = child.wait();

    assert!(saw_connected, "timed out waiting for DaemonUpdate::Connected");
    assert!(saw_screen, "timed out waiting for initial ScreenUpdated");
}
