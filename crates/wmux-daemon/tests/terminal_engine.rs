use wmux_daemon::terminal::{TerminalEngine, TerminalSignal};
use wmux_protocol::model::{PaneId, Rgb};

#[test]
fn feeds_ansi_truecolor_and_cjk_text_into_screen_and_capture() {
    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 40, 6);

    engine.feed(b"\x1b[38;2;255;100;50mHi\x1b[0m \xe4\xb8\xad\xe6\x96\x87\r\nline2");

    let screen = engine.snapshot_screen();
    assert_eq!(screen.cols, 40);
    assert_eq!(screen.rows, 6);
    assert_eq!(screen.rows_data[0][0].ch, 'H');
    assert_eq!(screen.rows_data[0][0].fg, Rgb::new(255, 100, 50));
    assert_eq!(screen.rows_data[0][3].ch, '中');
    assert!(screen.rows_data[0][3].flags.wide);
    assert!(screen.rows_data[0][4].flags.wide_spacer);
    assert_eq!(screen.rows_data[0][5].ch, '文');

    let captured = engine.capture_text(Some(5));
    assert!(captured.contains("Hi 中文"), "captured was: {captured:?}");
    assert!(captured.contains("line2"), "captured was: {captured:?}");
}

#[test]
fn retains_scrollback_history_and_scrolls_viewport() {
    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 20, 3);

    for i in 1..=8 {
        engine.feed(format!("row-{i}\r\n").as_bytes());
    }

    let bottom = engine.snapshot_screen();
    assert!(bottom.history_size >= 5);
    assert_eq!(bottom.display_offset, 0);

    engine.scroll(5);
    let scrolled = engine.snapshot_screen();
    assert!(scrolled.display_offset > 0);
    let top_row: String = scrolled.rows_data[0].iter().map(|c| c.ch).collect();
    assert!(top_row.trim().starts_with("row-"), "top_row was: {top_row:?}");
}

#[test]
fn extracts_osc7_cwd_on_windows_paths() {
    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 40, 5);

    let signals = engine.feed(b"\x1b]7;file://DESKTOP/E:/My%20Repo/wmux\x07hello");
    assert!(
        signals.contains(&TerminalSignal::CwdChanged("E:\\My Repo\\wmux".to_string())),
        "signals: {signals:?}"
    );
    assert_eq!(engine.cwd(), Some("E:\\My Repo\\wmux"));
}

#[test]
fn extracts_osc_notifications_bell_and_osc133_command_markers() {
    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 40, 5);

    let s1 = engine.feed(b"\x1b]9;Build succeeded\x07");
    assert!(
        s1.contains(&TerminalSignal::Notification {
            title: None,
            body: "Build succeeded".to_string(),
        }),
        "s1: {s1:?}"
    );

    let s2 = engine.feed(b"\x1b]777;notify;Claude Code;Need approval\x07");
    assert!(
        s2.contains(&TerminalSignal::Notification {
            title: Some("Claude Code".to_string()),
            body: "Need approval".to_string(),
        }),
        "s2: {s2:?}"
    );

    let s3 = engine.feed(b"\x1b]99;i=1:d=0;Tests green\x1b\\");
    assert!(
        s3.contains(&TerminalSignal::Notification {
            title: None,
            body: "Tests green".to_string(),
        }),
        "s3: {s3:?}"
    );

    let s4 = engine.feed(b"\x1b]133;C\x07running\x1b]133;D;0\x07");
    assert!(s4.contains(&TerminalSignal::CommandStarted), "s4: {s4:?}");
    assert!(
        s4.contains(&TerminalSignal::CommandFinished { exit_code: Some(0) }),
        "s4: {s4:?}"
    );

    let s5 = engine.feed(b"alert\x07");
    assert!(s5.contains(&TerminalSignal::Bell), "s5: {s5:?}");
}
