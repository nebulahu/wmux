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

#[test]
fn extracts_osc9_9_and_windows_powershell_cmd_prompt_cwd_changes() {
    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 120, 10);

    // 1. Windows Terminal OSC 9;9;<path> must update CWD without firing a toast notification.
    let s1 = engine.feed(b"\x1b]9;9;E:\\Projects\\backend\x07");
    assert!(
        s1.contains(&TerminalSignal::CwdChanged("E:\\Projects\\backend".to_string())),
        "s1: {s1:?}"
    );
    assert!(!s1.iter().any(|s| matches!(s, TerminalSignal::Notification { .. })));
    assert_eq!(engine.cwd(), Some("E:\\Projects\\backend"));

    // 2. Real directory in PowerShell / CMD prompt updates CWD even without OSC 7.
    let dir1 = tempfile::TempDir::new().unwrap();
    let dir2 = tempfile::TempDir::new().unwrap();
    let p1 = dir1.path().to_string_lossy().into_owned();
    let p2 = dir2.path().to_string_lossy().into_owned();

    let s2 = engine.feed(format!("\r\nPS {p1}> ").as_bytes());
    assert!(
        s2.contains(&TerminalSignal::CwdChanged(p1.clone())),
        "expected PowerShell prompt CWD {p1}, got {s2:?}"
    );
    assert_eq!(engine.cwd(), Some(p1.as_str()));

    let s3 = engine.feed(format!("\r\n{p2}>").as_bytes());
    assert!(
        s3.contains(&TerminalSignal::CwdChanged(p2.clone())),
        "expected CMD prompt CWD {p2}, got {s3:?}"
    );
    assert_eq!(engine.cwd(), Some(p2.as_str()));

    // Non-existent path in output should not overwrite valid CWD.
    let s4 = engine.feed(b"\r\nPS Z:\\definitely_not_a_real_wmux_dir_99999> ");
    assert!(!s4.iter().any(|s| matches!(s, TerminalSignal::CwdChanged(_))));
    assert_eq!(engine.cwd(), Some(p2.as_str()));
}

#[test]
fn emits_minimal_dirty_row_deltas_and_full_baseline_on_resize() {
    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 30, 6);
    engine.feed(b"row0-static");

    // 1. Initial delta is a full baseline frame.
    let d1 = engine.take_screen_delta(false).expect("initial full delta");
    assert!(d1.full);
    assert_eq!(d1.seq, 1);
    assert_eq!(d1.dirty_rows.len(), 6);

    let mut client_screen = wmux_protocol::model::TerminalScreen::from_full_delta(&d1).unwrap();

    // 2. No changes -> None (zero redundant IPC frames).
    assert!(engine.take_screen_delta(false).is_none());

    // 3. Writing on line 1 only marks line 1 dirty (not lines 0, 2, 3, 4, 5).
    engine.feed(b"\r\nrow1-updated");
    let d2 = engine.take_screen_delta(false).expect("partial delta");
    assert!(!d2.full);
    assert_eq!(d2.seq, 2);
    assert_eq!(d2.dirty_rows.len(), 1);
    assert_eq!(d2.dirty_rows[0].row, 1);

    assert!(client_screen.apply_delta(&d2));
    assert_eq!(client_screen, engine.snapshot_screen());

    // 4. Resize invalidates row dimensions and produces a full baseline delta.
    engine.resize(40, 8);
    let d3 = engine.take_screen_delta(false).expect("resize full delta");
    assert!(d3.full);
    assert_eq!(d3.seq, 3);
    assert_eq!(d3.cols, 40);
    assert_eq!(d3.rows, 8);
    assert!(client_screen.apply_delta(&d3));
    assert_eq!(client_screen, engine.snapshot_screen());
}

#[test]
fn searches_scrollback_and_screen_with_cjk_columns_case_and_regex() {
    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 40, 4);

    // Push line 0 into scrollback history by printing 8 lines into a 4-row terminal.
    engine.feed("中文 Error-404 failed\r\n".as_bytes());
    for i in 1..=7 {
        engine.feed(format!("normal log line {i}\r\n").as_bytes());
    }
    engine.feed(b"live ERROR-500 active");

    // 1. Case-insensitive literal search finds both history (Error-404) and live (ERROR-500).
    let (hits, truncated) = engine.search("error-", false, false, 100).unwrap();
    assert!(!truncated);
    assert_eq!(hits.len(), 2);
    // '中'(0..2) + '文'(2..4) + ' '(4..5) -> "Error-" occupies cols 5..11!
    assert!(hits[0].grid_line < 0, "first match should be in scrollback history");
    assert_eq!(hits[0].start_col, 5);
    assert_eq!(hits[0].end_col, 11);

    // 2. Case-sensitive literal search distinguishes Error vs ERROR.
    let (cs_hits, _) = engine.search("ERROR-", true, false, 100).unwrap();
    assert_eq!(cs_hits.len(), 1);
    assert_eq!(cs_hits[0].start_col, 5);

    // 3. Regex search works and invalid regex returns Err without panicking.
    let (re_hits, _) = engine.search(r"Error-\d{3}", true, true, 100).unwrap();
    assert_eq!(re_hits.len(), 1);
    assert_eq!(re_hits[0].start_col, 5);
    assert_eq!(re_hits[0].end_col, 14);
    assert!(engine.search("[unclosed", false, true, 100).is_err());

    // 4. Jumping viewport via set_display_offset brings the history match into visible rows 0..4!
    let target_offset = (2 - hits[0].grid_line).max(0) as usize;
    engine.set_display_offset(target_offset);
    let vis_row = hits[0].grid_line + engine.display_offset() as i32;
    assert!(
        (0..4).contains(&vis_row),
        "expected history match to be visible after set_display_offset, got vis_row={vis_row}"
    );

    // 5. When max_matches truncates, newest visible matches are preserved in chronological order.
    let (capped, is_trunc) = engine.search("line", false, false, 2).unwrap();
    assert!(is_trunc);
    assert_eq!(capped.len(), 2);
    assert!(capped[0].grid_line < capped[1].grid_line);
}
