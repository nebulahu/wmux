use std::time::Duration;
use wmux_app::ui::bridge::{DaemonBridge, DaemonUpdate, shutdown_background_daemon_once};
use wmux_app::ui::win32_window::is_process_alive;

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

    let daemon_pid = child.id();
    assert!(is_process_alive(daemon_pid), "wmuxd should be running before window close");

    // Simulate closing the GUI window: must terminate wmuxd.exe and all child shells cleanly.
    shutdown_background_daemon_once(true);
    let _ = child.wait();
    assert!(!is_process_alive(daemon_pid), "wmuxd must be completely exited after window close");

    assert!(saw_connected, "timed out waiting for DaemonUpdate::Connected");
    assert!(saw_screen, "timed out waiting for initial ScreenUpdated");
}
