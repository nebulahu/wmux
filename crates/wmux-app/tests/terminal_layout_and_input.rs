use gpui::{Keystroke, Modifiers};
use wmux_app::ui::key_encoding::encode_keystroke_to_pty;
use wmux_app::ui::terminal_element::{
    CursorBlinkState, build_row_segments, compute_terminal_metrics, resolve_terminal_font_family,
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
