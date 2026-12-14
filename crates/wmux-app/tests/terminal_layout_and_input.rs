use gpui::{Keystroke, Modifiers};
use wmux_app::ui::key_encoding::{encode_keystroke_to_pty, encode_paste_payload};
use wmux_app::ui::terminal_element::{
    CursorBlinkState, build_row_segments, compute_terminal_metrics, resolve_terminal_font_family,
};
use wmux_app::ui::terminal_links::{
    detect_urls_in_screen, extract_first_url_from_text, find_url_at_cell, validate_http_url,
};
use wmux_app::ui::win32_window::should_yield_key_to_ime;
use wmux_protocol::model::{CellFlags, Rgb, TerminalCell};

#[test]
fn falls_back_to_installed_monospace_font_when_preferred_font_is_missing() {
    let win10_fonts = vec![
        "Segoe UI".to_string(),
        "Microsoft YaHei UI".to_string(),
        "Consolas".to_string(),
        "Courier New".to_string(),
    ];

    assert_eq!(
        resolve_terminal_font_family("Cascadia Mono", &win10_fonts),
        "Consolas"
    );

    let win11_fonts = vec![
        "Segoe UI".to_string(),
        "Cascadia Mono".to_string(),
        "Consolas".to_string(),
    ];
    assert_eq!(
        resolve_terminal_font_family("cascadia mono", &win11_fonts),
        "Cascadia Mono"
    );
}

#[test]
fn computes_full_viewport_columns_even_if_m_glyph_is_wider_than_zero() {
    // Typical 1093px window minus 248px sidebar = 845px terminal width.
    // Proportional font like Segoe UI at 14px has M≈13px but '0'≈7.6px;
    // using '0' (ch advance) prevents cutting usable columns in half.
    let metrics = compute_terminal_metrics(0.0, 0.0, 845.0, 600.0, 14.0, 1.35, Some(13.0), Some(7.7));
    assert_eq!(metrics.cols, 107);
    assert_eq!(metrics.rows, 30);
    assert!((f32::from(metrics.cell_width) - 7.7).abs() < 0.01);
}

#[test]
fn row_segments_anchor_mixed_ascii_and_cjk_wide_cells_to_exact_columns() {
    let fg = Rgb::new(226, 232, 240);
    let bg = Rgb::new(15, 18, 25);
    let narrow = |ch: char| TerminalCell {
        ch,
        fg,
        bg,
        flags: CellFlags::default(),
    };
    let wide = |ch: char| TerminalCell {
        ch,
        fg,
        bg,
        flags: CellFlags {
            wide: true,
            ..Default::default()
        },
    };
    let spacer = || TerminalCell {
        ch: ' ',
        fg,
        bg,
        flags: CellFlags {
            wide_spacer: true,
            ..Default::default()
        },
    };

    // Row: "PS> 你好 ok" -> cols: P(0) S(1) >(2) ' '(3) 你(4..6) 好(6..8) ' '(8) o(9) k(10)
    let row = vec![
        narrow('P'),
        narrow('S'),
        narrow('>'),
        narrow(' '),
        wide('你'),
        spacer(),
        wide('好'),
        spacer(),
        narrow(' '),
        narrow('o'),
        narrow('k'),
    ];

    let segments = build_row_segments(&row);
    assert_eq!(segments.len(), 4);
    assert_eq!((segments[0].start_col, segments[0].wide, segments[0].text.as_str()), (0, false, "PS> "));
    assert_eq!((segments[1].start_col, segments[1].wide, segments[1].text.as_str()), (4, true, "你"));
    assert_eq!((segments[2].start_col, segments[2].wide, segments[2].text.as_str()), (6, true, "好"));
    assert_eq!((segments[3].start_col, segments[3].wide, segments[3].text.as_str()), (8, false, " ok"));
}

#[test]
fn plain_printable_keys_and_space_pass_through_for_windows_ime_while_controls_encode() {
    // Plain letter key must NOT be consumed in KeyDown so GPUI calls TranslateMessage
    // and Windows Chinese IME (WM_IME_COMPOSITION / WM_CHAR) can activate.
    let plain_n = Keystroke {
        modifiers: Modifiers::default(),
        key: "n".to_string(),
        key_char: Some("n".to_string()),
    };
    assert_eq!(encode_keystroke_to_pty(&plain_n), None);

    let shifted_a = Keystroke {
        modifiers: Modifiers {
            shift: true,
            ..Default::default()
        },
        key: "a".to_string(),
        key_char: Some("A".to_string()),
    };
    assert_eq!(encode_keystroke_to_pty(&shifted_a), None);

    let plain_space = Keystroke {
        modifiers: Modifiers::default(),
        key: "space".to_string(),
        key_char: Some(" ".to_string()),
    };
    assert_eq!(encode_keystroke_to_pty(&plain_space), None);

    // Control, Alt, and navigation/special keys still encode directly to VT bytes.
    let ctrl_c = Keystroke {
        modifiers: Modifiers {
            control: true,
            ..Default::default()
        },
        key: "c".to_string(),
        key_char: Some("\u{3}".to_string()),
    };
    assert_eq!(encode_keystroke_to_pty(&ctrl_c), Some(vec![0x03]));

    let ctrl_space = Keystroke {
        modifiers: Modifiers {
            control: true,
            ..Default::default()
        },
        key: "space".to_string(),
        key_char: None,
    };
    assert_eq!(encode_keystroke_to_pty(&ctrl_space), Some(vec![0x00]));

    let alt_x = Keystroke {
        modifiers: Modifiers {
            alt: true,
            ..Default::default()
        },
        key: "x".to_string(),
        key_char: Some("x".to_string()),
    };
    assert_eq!(encode_keystroke_to_pty(&alt_x), Some(b"\x1bx".to_vec()));

    let enter = Keystroke {
        modifiers: Modifiers::default(),
        key: "enter".to_string(),
        key_char: None,
    };
    assert_eq!(encode_keystroke_to_pty(&enter), Some(b"\r".to_vec()));
}

#[test]
fn cursor_blink_toggles_on_interval_resets_on_input_and_pauses_when_unfocused() {
    let mut blink = CursorBlinkState::new(0, 530);
    assert!(blink.is_visible());

    // Before interval elapses, cursor stays visible.
    assert!(!blink.advance(400));
    assert!(blink.is_visible());

    // At interval boundary, cursor blinks off.
    assert!(blink.advance(530));
    assert!(!blink.is_visible());

    // Typing resets cursor immediately to visible and restarts the blink timer.
    blink.reset(600);
    assert!(blink.is_visible());
    assert!(!blink.advance(1000));
    assert!(blink.is_visible());
    assert!(blink.advance(1130));
    assert!(!blink.is_visible());

    // Losing focus keeps cursor steady visible and pauses blinking.
    blink.set_focused(false, 1200);
    assert!(blink.is_visible());
    assert!(!blink.advance(2500));
    assert!(blink.is_visible());
}

#[test]
fn yields_backspace_and_control_keys_to_windows_ime_while_composing() {
    const VK_BACK: u32 = 0x08;
    const VK_PROCESSKEY: u32 = 0xE5;

    // Normal non-IME Backspace: ImmGetVirtualKey returns VK_PROCESSKEY (0xE5) and no composition/candidates.
    assert!(!should_yield_key_to_ime(VK_PROCESSKEY, 0, 0));
    assert!(!should_yield_key_to_ime(0, 0, 0));

    // IME intercepted Backspace (WM_KEYDOWN had VK_PROCESSKEY): ImmGetVirtualKey returns VK_BACK.
    assert!(should_yield_key_to_ime(VK_BACK, 0, 0));

    // IME has active composition string or open candidate list (e.g., Sogou / Microsoft Pinyin).
    assert!(should_yield_key_to_ime(VK_PROCESSKEY, 6, 0));
    assert!(should_yield_key_to_ime(VK_PROCESSKEY, 0, 128));
}

#[test]
fn normalizes_multiline_paste_and_modified_enter_keys_for_conpty() {
    assert_eq!(
        encode_paste_payload("echo 1\necho 2\r\necho 3", false),
        b"echo 1\recho 2\recho 3".to_vec()
    );
    assert_eq!(
        encode_paste_payload("line1\nline2", true),
        b"\x1b[200~line1\rline2\x1b[201~".to_vec()
    );

    let shift_enter = Keystroke {
        modifiers: Modifiers {
            shift: true,
            ..Default::default()
        },
        key: "enter".to_string(),
        key_char: None,
    };
    assert_eq!(encode_keystroke_to_pty(&shift_enter), Some(b"\n".to_vec()));

    let alt_enter = Keystroke {
        modifiers: Modifiers {
            alt: true,
            ..Default::default()
        },
        key: "enter".to_string(),
        key_char: None,
    };
    assert_eq!(encode_keystroke_to_pty(&alt_enter), Some(b"\x1b\r".to_vec()));
}

#[test]
fn detects_single_and_wrapped_terminal_urls_and_validates_http_schemes() {
    let fg = Rgb::new(226, 232, 240);
    let bg = Rgb::new(15, 18, 25);
    let to_cells = |s: &str, width: usize| -> Vec<TerminalCell> {
        let mut v: Vec<TerminalCell> = s
            .chars()
            .map(|ch| TerminalCell {
                ch,
                fg,
                bg,
                flags: CellFlags::default(),
            })
            .collect();
        while v.len() < width {
            v.push(TerminalCell {
                ch: ' ',
                fg,
                bg,
                flags: CellFlags::default(),
            });
        }
        v
    };

    // Row 0 has parenthesized URL; Row 1..2 has a soft-wrapped URL across column boundary (width=30)
    let rows = vec![
        to_cells("See (https://github.com/wmux).", 30),
        to_cells("Visit https://example.com/very", 30),
        to_cells("/long/path?x=1&y=2 now", 30),
    ];

    let urls = detect_urls_in_screen(&rows);
    assert_eq!(urls.len(), 2);
    assert_eq!(urls[0].url, "https://github.com/wmux");
    assert_eq!(urls[0].start, (5, 0));
    assert_eq!(urls[0].end, (27, 0));

    assert_eq!(urls[1].url, "https://example.com/very/long/path?x=1&y=2");
    assert_eq!(urls[1].start, (6, 1));
    assert_eq!(urls[1].end, (17, 2));

    assert!(find_url_at_cell(&rows, 10, 0).is_some());
    assert!(find_url_at_cell(&rows, 3, 2).is_some());
    assert!(find_url_at_cell(&rows, 0, 0).is_none());

    assert_eq!(
        extract_first_url_from_text("error details: https://docs.rs/gpui/latest/gpui/!"),
        Some("https://docs.rs/gpui/latest/gpui/".to_string())
    );
    assert_eq!(validate_http_url("javascript:alert(1)"), None);
    assert_eq!(validate_http_url("file:///C:/Windows/System32/cmd.exe"), None);
}

#[test]
fn box_drawing_geometry_and_scaled_dpi_metrics_align_cleanly() {
    use wmux_app::ui::terminal_element::{
        BoxStrokes, box_drawing_strokes, build_row_segments, compute_terminal_metrics_scaled,
    };

    assert_eq!(box_drawing_strokes('┌'), Some(BoxStrokes::new(0, 1, 0, 1)));
    assert_eq!(box_drawing_strokes('╋'), Some(BoxStrokes::new(2, 2, 2, 2)));
    assert_eq!(box_drawing_strokes('A'), None);

    let fg = Rgb::new(200, 200, 200);
    let bg = Rgb::new(15, 18, 25);
    let row: Vec<TerminalCell> = "┌─Title─┐"
        .chars()
        .map(|ch| TerminalCell {
            ch,
            fg,
            bg,
            flags: CellFlags::default(),
        })
        .collect();
    let segs = build_row_segments(&row);
    // Box-drawing chars are blanked in text segments so DirectWrite doesn't draw gapped glyphs over quad lines.
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].text, "  Title  ");

    // Verify origin & line_height snap to device pixels on 125% / 150% DPI while preserving subpixel glyph advance.
    let m125 = compute_terminal_metrics_scaled(0.3, 0.3, 800.0, 600.0, 14.0, 1.35, Some(8.42), Some(8.42), 1.25);
    assert!((f32::from(m125.cell_width) - 8.42).abs() < 1e-3);
    let ox_dev = f32::from(m125.origin.x) * 1.25;
    assert!(
        (ox_dev - ox_dev.round()).abs() < 1e-3,
        "origin.x should snap to integer device pixel at 125% DPI, got {ox_dev}"
    );
    let m150 = compute_terminal_metrics_scaled(0.3, 0.3, 800.0, 600.0, 14.0, 1.35, Some(8.42), Some(8.42), 1.5);
    let lh_dev = f32::from(m150.line_height) * 1.5;
    assert!(
        (lh_dev - lh_dev.round()).abs() < 1e-3,
        "line_height should snap to integer device pixel at 150% DPI, got {lh_dev}"
    );
}

#[test]
fn pane_search_state_cycles_matches_projects_viewport_and_computes_scroll_offset() {
    use wmux_app::ui::search_bar::{PaneSearchState, SearchKeyOutcome};
    use wmux_protocol::model::{PaneId, TerminalSearchMatch};

    let pane_id = PaneId::new();
    let mut st = PaneSearchState::default();
    st.open_for_pane(pane_id, Some("error".to_string()));
    assert!(st.open);
    assert_eq!(st.query, "error");

    st.apply_results(
        pane_id,
        vec![
            TerminalSearchMatch {
                grid_line: -40,
                start_col: 2,
                end_col: 7,
            },
            TerminalSearchMatch {
                grid_line: 3,
                start_col: 0,
                end_col: 5,
            },
        ],
        false,
        None,
    );
    // Defaults to most recent match (index 1, grid_line=3).
    assert_eq!(st.active_idx, Some(1));
    // Match at row 3 in a 10-row screen (offset=0) is already comfortably visible -> None.
    assert_eq!(st.desired_scroll_offset(0, 10, 100), None);
    let vis = st.visible_highlights(pane_id, 0, 10);
    assert_eq!(vis.len(), 1);
    assert_eq!(vis[0].row, 3);
    assert!(vis[0].is_current);

    // Shift+Enter steps backward to match 0 at grid_line = -40 -> needs scroll offset ~45!
    assert_eq!(st.handle_key("enter", false, false, true), SearchKeyOutcome::StepMatch(-1));
    let _ = st.step_match(-1);
    assert_eq!(st.active_idx, Some(0));
    let target_off = st.desired_scroll_offset(0, 10, 100).expect("should scroll into history");
    assert_eq!(target_off, 45);
    let vis_scrolled = st.visible_highlights(pane_id, target_off, 10);
    assert_eq!(vis_scrolled.len(), 1);
    assert_eq!(vis_scrolled[0].row, 5);
}

#[test]
fn row_segments_sanitize_control_bidi_and_isolate_non_ascii_chars() {
    use wmux_app::ui::terminal_element::build_row_segments;

    let fg = Rgb::new(220, 220, 220);
    let bg = Rgb::new(15, 18, 25);
    let chars = ['A', '\x07', '\u{200B}', '\u{202E}', 'B', '❯', '➜', 'C'];
    let row: Vec<TerminalCell> = chars
        .into_iter()
        .map(|ch| TerminalCell {
            ch,
            fg,
            bg,
            flags: CellFlags::default(),
        })
        .collect();

    let segs = build_row_segments(&row);
    // ASCII batch "A   B", then isolated '❯', isolated '➜', then ASCII "C".
    assert_eq!(segs.len(), 4);
    assert_eq!(segs[0].start_col, 0);
    assert_eq!(segs[0].text, "A   B");
    assert_eq!(segs[1].start_col, 5);
    assert_eq!(segs[1].text, "❯");
    assert_eq!(segs[2].start_col, 6);
    assert_eq!(segs[2].text, "➜");
    assert_eq!(segs[3].start_col, 7);
    assert_eq!(segs[3].text, "C");
}

#[test]
fn word_and_line_selection_bounds_support_git_branches_and_cjk() {
    use wmux_app::ui::terminal_element::{select_line_bounds_in_row, select_word_bounds_in_row};

    let fg = Rgb::new(220, 220, 220);
    let bg = Rgb::new(15, 18, 25);
    let line = "  codex/fix-azyv-1489-supergroup  ";
    let row: Vec<TerminalCell> = line
        .chars()
        .map(|ch| TerminalCell {
            ch,
            fg,
            bg,
            flags: CellFlags::default(),
        })
        .collect();

    // Double-clicking anywhere inside the branch name selects the entire branch token.
    assert_eq!(select_word_bounds_in_row(&row, 10), Some((2, 31)));
    assert_eq!(select_word_bounds_in_row(&row, 0), None);
    // Triple-clicking selects trimmed non-whitespace line bounds.
    assert_eq!(select_line_bounds_in_row(&row), Some((2, 31)));
}

#[test]
fn pty_grid_from_viewport_matches_classic_mode_and_respects_short_panes() {
    use wmux_app::ui::terminal_element::{
        PANE_CANVAS_OUTER_INSET_X_PX, compute_pty_grid_from_viewport,
        compute_terminal_metrics_scaled,
    };

    // Short pane (300px tall -> 15 rows at 19px line height) MUST report 15 rows, not a hardcoded 28.
    let (cols_short, rows_short) =
        compute_pty_grid_from_viewport(900.0, 300.0, 14.0, 1.35, Some(8.4), Some(8.4), 1.0);
    assert_eq!(rows_short, 15);
    assert!(rows_short < 28);

    // Classic / Alt-Screen canvas has `PANE_CANVAS_OUTER_INSET_X_PX` on each side of the pane body,
    // so Blocks mode (Prompt Dock / Running Card) and Alt-Screen compute identical `(cols, rows)`.
    let classic = compute_terminal_metrics_scaled(
        0.0,
        0.0,
        900.0 - PANE_CANVAS_OUTER_INSET_X_PX * 2.0,
        300.0,
        14.0,
        1.35,
        Some(8.4),
        Some(8.4),
        1.0,
    );
    assert_eq!((cols_short, rows_short), (classic.cols, classic.rows));
}
