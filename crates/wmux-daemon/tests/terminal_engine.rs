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

    let s4 = engine.feed(b"\x1b]133;A\x07PS> \x1b]133;B\x07echo hi\r\n\x1b]133;C;cmdline=echo%20hi\x07running\x1b]133;D;0\x07");
    assert!(s4.contains(&TerminalSignal::PromptStarted), "s4: {s4:?}");
    assert!(s4.contains(&TerminalSignal::CommandInputStarted), "s4: {s4:?}");
    assert!(
        s4.contains(&TerminalSignal::CommandStarted {
            command: Some("echo hi".to_string())
        }),
        "s4: {s4:?}"
    );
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

#[test]
fn block_store_tracks_osc133_lifecycle_alt_screen_cmd_heuristic_and_retention() {
    use wmux_daemon::blocks::BlockStore;
    use wmux_protocol::model::BlockState;

    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 80, 12);
    let mut store = BlockStore::with_limits(pane_id, "pwsh", 3, 200, 60);

    // 1. Complete command with OSC 133 A/B/C/D in a single chunk (tests chunked anti-drift hook).
    let mut mutations = Vec::new();
    engine.feed_with_hook(
        b"\x1b]133;A\x07PS E:\\repo> \x1b]133;B\x07cargo test\r\n\x1b]133;C;cmdline=cargo%20test\x07running 2 tests\r\ntest ok\r\n\x1b]133;D;0\x07\x1b]133;A\x07PS E:\\repo> \x1b]133;B\x07",
        |term, sig| {
            mutations.extend(store.on_signal(term, sig, Some("main")));
        },
    );
    assert_eq!(mutations.len(), 2); // Running + Completed
    let blocks = store.all_blocks();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].summary.command, "cargo test");
    assert_eq!(blocks[0].summary.state, BlockState::Completed { exit_code: Some(0) });
    assert_eq!(blocks[0].summary.git_branch.as_deref(), Some("main"));
    assert!(blocks[0].plain_output().contains("running 2 tests"));
    assert!(blocks[0].plain_output().contains("test ok"));

    // 2. Alt-screen command produces a clean summary block with alt_screen_used = true.
    engine.feed_with_hook(
        b"vim main.rs\r\n\x1b]133;C;cmdline=vim%20main.rs\x07\x1b[?1049hFULLSCREEN TUI\x1b[?1049l\x1b]133;D;0\x07",
        |term, sig| {
            store.on_signal(term, sig, Some("main"));
        },
    );
    let blocks = store.all_blocks();
    assert_eq!(blocks.len(), 2);
    assert!(blocks[1].summary.alt_screen_used);
    assert!(blocks[1].lines.is_empty());

    // 3. Retention limit (max_blocks = 3) evicts oldest block cleanly.
    for i in 1..=3 {
        let payload = format!(
            "\x1b]133;A\x07PS> \x1b]133;B\x07echo {i}\r\n\x1b]133;C;cmdline=echo%20{i}\x07out-{i}\r\n\x1b]133;D;0\x07"
        );
        engine.feed_with_hook(payload.as_bytes(), |term, sig| {
            store.on_signal(term, sig, None);
        });
    }
    let blocks = store.all_blocks();
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0].summary.command, "echo 1");
    assert_eq!(blocks[2].summary.command, "echo 3");

    // 4. Delete middle block.
    let mid_id = blocks[1].summary.id;
    assert!(store.delete_block(mid_id));
    assert!(!store.delete_block(mid_id));
    assert_eq!(store.all_blocks().len(), 2);

    // 5. CMD heuristic starts block on Enter and closes on next OSC 133;A prompt return.
    let mut cmd_engine = TerminalEngine::new(pane_id, 80, 10);
    let mut cmd_store = BlockStore::new(pane_id, "cmd");
    cmd_engine.feed_with_hook(b"\x1b]133;A\x07C:\\repo>\x1b]133;B\x07dir", |term, sig| {
        cmd_store.on_signal(term, sig, None);
    });
    let started = cmd_store.on_user_input(&cmd_engine, b"\r", None);
    assert_eq!(started.len(), 1);
    assert_eq!(cmd_store.active_summary().unwrap().command, "dir");

    cmd_engine.feed_with_hook(b"\r\nfile1.txt\r\n\x1b]133;A\x07C:\\repo>\x1b]133;B\x07", |term, sig| {
        cmd_store.on_signal(term, sig, None);
    });
    assert!(cmd_store.active_summary().is_none());
    let cmd_blocks = cmd_store.all_blocks();
    assert_eq!(cmd_blocks.len(), 1);
    assert_eq!(cmd_blocks[0].summary.command, "dir");
    assert!(cmd_blocks[0].plain_output().contains("file1.txt"));
}

#[test]
fn block_store_handles_cancelled_state_total_line_eviction_truncation_and_fallback_without_preexec() {
    use wmux_daemon::blocks::BlockStore;
    use wmux_protocol::model::BlockState;

    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 80, 12);
    // max_blocks = 10, max_total_lines = 100 (minimum enforced), max_lines_per_block = 50 (minimum enforced)
    let mut store = BlockStore::with_limits(pane_id, "pwsh", 10, 100, 50);

    // 1. Active running block cancelled via `mark_active_cancelled`.
    engine.feed_with_hook(
        b"\x1b]133;A\x07PS> \x1b]133;B\x07sleep 99\r\n\x1b]133;C;cmdline=sleep%2099\x07working...\r\n",
        |term, sig| {
            store.on_signal(term, sig, Some("dev"));
        },
    );
    assert_eq!(
        store.active_summary().map(|s| s.state),
        Some(BlockState::Running)
    );
    let cancelled = store
        .mark_active_cancelled(&engine)
        .expect("active running block should be cancellable");
    assert_eq!(cancelled.summary.state, BlockState::Cancelled);
    assert!(cancelled.summary.finished_at_ms.is_some());
    assert!(cancelled.plain_output().contains("working..."));
    assert!(store.active_summary().is_none());
    // Cancelling again when idle is a no-op.
    assert!(store.mark_active_cancelled(&engine).is_none());

    // 2. Single block exceeding `max_lines_per_block` (50) preserves head + tail and reports omitted count.
    let mut big_payload = String::from("\x1b]133;A\x07PS> \x1b]133;B\x07gen-logs\r\n\x1b]133;C;cmdline=gen-logs\x07");
    for i in 1..=80 {
        big_payload.push_str(&format!("log-row-{i}\r\n"));
    }
    big_payload.push_str("\x1b]133;D;0\x07");
    engine.feed_with_hook(big_payload.as_bytes(), |term, sig| {
        store.on_signal(term, sig, None);
    });
    let blocks = store.all_blocks();
    let big = blocks.last().expect("big block archived");
    assert_eq!(big.summary.total_lines, 80);
    assert_eq!(big.lines.len(), 50);
    assert_eq!(big.summary.truncated_head_lines, 30);
    assert_eq!(big.lines.first().unwrap().plain_text().trim(), "log-row-1");
    assert_eq!(big.lines.last().unwrap().plain_text().trim(), "log-row-80");

    // 3. Total-line retention limit (100) evicts oldest blocks via VecDeque without panicking.
    for run in 0..4 {
        let mut payload = format!(
            "\x1b]133;A\x07PS> \x1b]133;B\x07batch-{run}\r\n\x1b]133;C;cmdline=batch-{run}\x07"
        );
        for l in 1..=40 {
            payload.push_str(&format!("b{run}-line-{l}\r\n"));
        }
        payload.push_str("\x1b]133;D;0\x07");
        engine.feed_with_hook(payload.as_bytes(), |term, sig| {
            store.on_signal(term, sig, None);
        });
    }
    let retained = store.all_blocks();
    let retained_lines: usize = retained.iter().map(|b| b.lines.len()).sum();
    assert!(
        retained_lines <= 100,
        "retained lines ({retained_lines}) must obey max_total_lines=100"
    );
    assert_eq!(retained.last().unwrap().summary.command, "batch-3");

    // 4. Output line identical to the command is NOT stripped when 133;C started on the next line.
    engine.feed_with_hook(
        b"\x1b]133;A\x07PS> \x1b]133;B\x07echo-self\r\n\x1b]133;C;cmdline=echo-self\x07echo-self\r\n\x1b]133;D;0\x07",
        |term, sig| {
            store.on_signal(term, sig, None);
        },
    );
    let self_block = store.all_blocks().pop().unwrap();
    assert_eq!(self_block.plain_output().trim(), "echo-self");

    // 5. Fallback without preexec (`133;A/B` + `133;D`, missing `133;C`) archives command & output.
    let mut fb_engine = TerminalEngine::new(pane_id, 80, 10);
    let mut fb_store = BlockStore::new(pane_id, "pwsh");
    fb_engine.feed_with_hook(
        b"\x1b]133;A\x07PS> \x1b]133;B\x07fallback-cmd\r\nfallback-out\r\n\x1b]133;D;2\x07",
        |term, sig| {
            fb_store.on_signal(term, sig, Some("feat"));
        },
    );
    let fb_blocks = fb_store.all_blocks();
    assert_eq!(fb_blocks.len(), 1);
    assert_eq!(fb_blocks[0].summary.command, "fallback-cmd");
    assert_eq!(
        fb_blocks[0].summary.state,
        BlockState::Completed { exit_code: Some(2) }
    );
    assert_eq!(fb_blocks[0].plain_output().trim(), "fallback-out");
    assert_eq!(fb_blocks[0].summary.git_branch.as_deref(), Some("feat"));
}

#[test]
fn osc7_decodes_percent_chinese_unc_and_heuristic_ignores_command_output_and_alt_screen() {
    let pane_id = PaneId::new();
    let mut engine = TerminalEngine::new(pane_id, 120, 10);

    // 1. Percent-encoded `%2520`, spaces, `#`, and UTF-8 Chinese characters round-trip cleanly.
    let s1 = engine.feed(
        b"\x1b]7;file:///E:/My%20Dir/%E4%B8%AD%E6%96%87/100%2520%20%231\x07",
    );
    assert!(
        s1.contains(&TerminalSignal::CwdChanged(
            r"E:\My Dir\中文\100%20 #1".to_string()
        )),
        "s1: {s1:?}"
    );
    assert_eq!(engine.cwd(), Some(r"E:\My Dir\中文\100%20 #1"));

    // 2. Windows UNC path from `file://server/share/dir`.
    if cfg!(windows) {
        let s_unc = engine.feed(b"\x1b]7;file://fileserver/proj%20share/sub\x07");
        assert!(
            s_unc.contains(&TerminalSignal::CwdChanged(
                r"\\fileserver\proj share\sub".to_string()
            )),
            "s_unc: {s_unc:?}"
        );
    }

    // 3. Real directories for heuristic false-positive regression checks.
    let dir_real = tempfile::TempDir::new().unwrap();
    let dir_other = tempfile::TempDir::new().unwrap();
    let real_path = dir_real.path().to_string_lossy().into_owned();
    let other_path = dir_other.path().to_string_lossy().into_owned();

    engine.feed(
        format!(
            "\x1b]7;file:///{}\x07\x1b]133;A\x07PS {real_path}> \x1b]133;B\x07",
            real_path.replace('\\', "/")
        )
        .as_bytes(),
    );
    assert_eq!(engine.cwd(), Some(real_path.as_str()));

    // 4. Command output between 133;C and 133;D (even an exact `PS <other_dir>> ` line!) must NOT hijack CWD.
    let s_mid = engine.feed(format!("\x1b]133;C\x07\r\nPS {other_path}> ").as_bytes());
    assert!(
        !s_mid.iter().any(|s| matches!(s, TerminalSignal::CwdChanged(_))),
        "mid-command output must not trigger CwdChanged: {s_mid:?}"
    );
    assert_eq!(engine.cwd(), Some(real_path.as_str()));

    // 5. Even on 133;D before 133;A arrives, cursor still sits on command output -> must NOT hijack CWD.
    let s_fin = engine.feed(b"\x1b]133;D;0\x07");
    assert!(
        !s_fin.iter().any(|s| matches!(s, TerminalSignal::CwdChanged(_))),
        "133;D before next prompt must not trigger CwdChanged: {s_fin:?}"
    );
    assert_eq!(engine.cwd(), Some(real_path.as_str()));

    // 6. After returning to prompt, a non-empty log line `<other_dir>> log text` must NOT hijack CWD.
    let s_log = engine.feed(format!("\x1b]133;A\x07\r\n{other_path}> build log line").as_bytes());
    assert!(
        !s_log.iter().any(|s| matches!(s, TerminalSignal::CwdChanged(_))),
        "non-prompt line with trailing text must not trigger CwdChanged: {s_log:?}"
    );
    assert_eq!(engine.cwd(), Some(real_path.as_str()));

    // 7. Alt-screen content resembling `PS <other_dir>> ` must NOT hijack CWD.
    let s_alt = engine.feed(format!("\x1b[?1049hPS {other_path}> ").as_bytes());
    assert!(
        !s_alt.iter().any(|s| matches!(s, TerminalSignal::CwdChanged(_))),
        "alt-screen content must not trigger CwdChanged: {s_alt:?}"
    );
    assert_eq!(engine.cwd(), Some(real_path.as_str()));
}
