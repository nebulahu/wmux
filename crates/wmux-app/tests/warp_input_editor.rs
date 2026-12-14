use std::fs;
use std::path::Path;
use tempfile::TempDir;
use wmux_app::ui::warp_input::{
    CommandTokenKind, CompletionKind, WarpInputAction, WarpInputGeometry, WarpInputState,
    WarpLineGeometry, compute_completions, format_submission_for_shell,
    format_submission_for_shell_with_options, next_grapheme_boundary, prev_grapheme_boundary,
    should_use_warp_input, tokenize_command_line,
};
use wmux_protocol::model::PaneViewMode;

fn key(
    ed: &mut WarpInputState,
    k: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    cwd: Option<&Path>,
    shell: &str,
) -> WarpInputAction {
    ed.handle_key(k, ctrl, alt, shift, cwd, shell)
}

#[test]
fn utf8_cjk_and_grapheme_cursor_movement_and_deletion() {
    let mut ed = WarpInputState::new();
    ed.commit_text("echo 你好世界 e\u{0301} ok");
    assert_eq!(ed.cursor(), ed.text().len());

    // Move left across "ok" (2) + space (1) + combining é (1 grapheme!) + space (1)
    for _ in 0..5 {
        assert_eq!(
            key(&mut ed, "left", false, false, false, None, "pwsh"),
            WarpInputAction::Consumed
        );
    }
    assert_eq!(&ed.text()[..ed.cursor()], "echo 你好世界");

    // Backspace deletes exactly one CJK character ('界')
    assert_eq!(
        key(&mut ed, "backspace", false, false, false, None, "pwsh"),
        WarpInputAction::Consumed
    );
    assert_eq!(ed.text(), "echo 你好世 e\u{0301} ok");

    // Move right past space and delete the combining grapheme `e\u{0301}` as a single unit
    key(&mut ed, "right", false, false, false, None, "pwsh");
    assert_eq!(
        key(&mut ed, "delete", false, false, false, None, "pwsh"),
        WarpInputAction::Consumed
    );
    assert_eq!(ed.text(), "echo 你好世  ok");

    // Home / End move cleanly to line boundaries
    key(&mut ed, "home", false, false, false, None, "pwsh");
    assert_eq!(ed.cursor(), 0);
    key(&mut ed, "end", false, false, false, None, "pwsh");
    assert_eq!(ed.cursor(), ed.text().len());

    // ZWJ emoji grapheme stepping stays on valid UTF-8 boundaries
    let zwj = "a👨‍👩‍👧b";
    assert_eq!(next_grapheme_boundary(zwj, 0), 1);
    let after_emoji = next_grapheme_boundary(zwj, 1);
    assert_eq!(&zwj[1..after_emoji], "👨‍👩‍👧");
    assert_eq!(prev_grapheme_boundary(zwj, after_emoji), 1);
}

#[test]
fn word_jumps_and_word_deletes() {
    let mut ed = WarpInputState::new();
    ed.commit_text("cargo test --workspace 你好");

    // Ctrl+Left jumps over "你好"
    key(&mut ed, "left", true, false, false, None, "pwsh");
    assert_eq!(&ed.text()[ed.cursor()..], "你好");

    // Ctrl+Left jumps over "workspace"
    key(&mut ed, "left", true, false, false, None, "pwsh");
    assert_eq!(&ed.text()[ed.cursor()..], "workspace 你好");

    // Ctrl+Shift+Right selects "workspace"
    key(&mut ed, "right", true, false, true, None, "pwsh");
    assert_eq!(ed.selected_text(), Some("workspace"));

    // Ctrl+Right without shift collapses/moves past "你好"
    key(&mut ed, "right", true, false, false, None, "pwsh");
    assert_eq!(ed.cursor(), ed.text().len());
    assert_eq!(ed.selected_text(), None);

    // Ctrl+Backspace deletes "你好"
    key(&mut ed, "backspace", true, false, false, None, "pwsh");
    assert_eq!(ed.text(), "cargo test --workspace ");

    // Home then Ctrl+Delete deletes "cargo"
    key(&mut ed, "home", false, false, false, None, "pwsh");
    key(&mut ed, "delete", true, false, false, None, "pwsh");
    assert_eq!(ed.text(), " test --workspace ");
}

#[test]
fn selection_copy_cut_paste_and_ctrl_c_semantics() {
    let mut ed = WarpInputState::new();
    ed.commit_text("git commit -m \"hello\"");

    // Select all -> Ctrl+C copies selection without clearing text
    assert_eq!(
        key(&mut ed, "a", true, false, false, None, "pwsh"),
        WarpInputAction::Consumed
    );
    assert_eq!(
        key(&mut ed, "c", true, false, false, None, "pwsh"),
        WarpInputAction::CopyToClipboard("git commit -m \"hello\"".to_string())
    );
    assert_eq!(ed.text(), "git commit -m \"hello\"");

    // Double-click word select on "commit"
    ed.select_word_at(5);
    assert_eq!(ed.selected_text(), Some("commit"));

    // Ctrl+X cuts selection
    assert_eq!(
        key(&mut ed, "x", true, false, false, None, "pwsh"),
        WarpInputAction::CopyToClipboard("commit".to_string())
    );
    assert_eq!(ed.text(), "git  -m \"hello\"");

    // Ctrl+V requests paste, then host pastes multi-line text normalizing CRLF
    assert_eq!(
        key(&mut ed, "v", true, false, false, None, "pwsh"),
        WarpInputAction::RequestPaste
    );
    ed.paste("status\r\ngit diff");
    assert_eq!(ed.text(), "git status\ngit diff -m \"hello\"");
    assert_eq!(ed.line_count(), 2);

    // Triple-click line select selects only the targeted line
    ed.select_line_at(2);
    assert_eq!(ed.selected_text(), Some("git status"));

    // Clear selection, then Ctrl+C on non-empty buffer clears buffer (matching Warp)
    ed.clear_selection();
    assert_eq!(
        key(&mut ed, "c", true, false, false, None, "pwsh"),
        WarpInputAction::Consumed
    );
    assert!(ed.is_empty());

    // Ctrl+C on empty buffer forwards interrupt signal to PTY
    assert_eq!(
        key(&mut ed, "c", true, false, false, None, "pwsh"),
        WarpInputAction::ForwardCtrlC
    );
}

#[test]
fn undo_and_redo_stack() {
    let mut ed = WarpInputState::new();
    ed.commit_text("echo one");
    ed.commit_text(" two");
    ed.commit_text(" three");
    assert_eq!(ed.text(), "echo one two three");
    assert!(ed.can_undo());
    assert!(!ed.can_redo());

    // Ctrl+Z twice
    key(&mut ed, "z", true, false, false, None, "pwsh");
    assert_eq!(ed.text(), "echo one two");
    key(&mut ed, "z", true, false, false, None, "pwsh");
    assert_eq!(ed.text(), "echo one");
    assert!(ed.can_redo());

    // Ctrl+Y redo
    key(&mut ed, "y", true, false, false, None, "pwsh");
    assert_eq!(ed.text(), "echo one two");

    // Ctrl+Shift+Z redo
    key(&mut ed, "z", true, false, true, None, "pwsh");
    assert_eq!(ed.text(), "echo one two three");

    // New edit clears redo stack
    key(&mut ed, "z", true, false, false, None, "pwsh");
    assert!(ed.can_redo());
    ed.commit_text("!");
    assert!(!ed.can_redo());
    assert_eq!(ed.text(), "echo one two!");
}

#[test]
fn multiline_shift_enter_growth_scrolling_and_submit() {
    let mut ed = WarpInputState::new();
    ed.commit_text("line 1");
    assert_eq!(ed.visible_line_count(), 1);

    for i in 2..=8 {
        assert_eq!(
            key(&mut ed, "enter", false, false, true, None, "pwsh"),
            WarpInputAction::Consumed
        );
        ed.commit_text(&format!("line {i}"));
    }
    assert_eq!(ed.line_count(), 8);
    // Capped at max visible lines (6) and scrolled to keep cursor visible
    assert_eq!(ed.visible_line_count(), 6);
    assert_eq!(ed.scroll_top_line(), 2);

    // Move up inside multi-line buffer moves cursor line (does NOT trigger history)
    key(&mut ed, "up", false, false, false, None, "pwsh");
    assert_eq!(ed.cursor_line_col().0, 6);

    // Plain Enter submits full multi-line command and resets editor
    let action = key(&mut ed, "enter", false, false, false, None, "pwsh");
    assert_eq!(
        action,
        WarpInputAction::SubmitCommand(
            "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8".to_string()
        )
    );
    assert!(ed.is_empty());
    assert_eq!(ed.line_count(), 1);
    assert_eq!(ed.scroll_top_line(), 0);
}

#[test]
fn history_up_down_preserves_unsent_draft_and_deduplicates() {
    let mut ed = WarpInputState::new();
    ed.seed_history(["git status", "cargo test", "git status", "npm run dev"]);
    assert_eq!(ed.history(), &["cargo test", "git status", "npm run dev"]);

    // Type an unsent draft
    ed.commit_text("my draft cmd");

    // Up cycles newest -> older
    key(&mut ed, "up", false, false, false, None, "pwsh");
    assert_eq!(ed.text(), "npm run dev");
    key(&mut ed, "up", false, false, false, None, "pwsh");
    assert_eq!(ed.text(), "git status");
    key(&mut ed, "up", false, false, false, None, "pwsh");
    assert_eq!(ed.text(), "cargo test");

    // Extra Up stays at oldest
    key(&mut ed, "up", false, false, false, None, "pwsh");
    assert_eq!(ed.text(), "cargo test");

    // Down returns through newer entries back to preserved draft
    key(&mut ed, "down", false, false, false, None, "pwsh");
    assert_eq!(ed.text(), "git status");
    key(&mut ed, "down", false, false, false, None, "pwsh");
    assert_eq!(ed.text(), "npm run dev");
    key(&mut ed, "down", false, false, false, None, "pwsh");
    assert_eq!(ed.text(), "my draft cmd");
}

#[test]
fn reverse_search_ctrl_r_filters_cycles_accepts_and_cancels() {
    let mut ed = WarpInputState::new();
    ed.seed_history([
        "cargo build --release",
        "git log --oneline",
        "cargo test -p wmux-app",
        "docker compose up -d",
        "cargo clippy --workspace",
    ]);
    ed.commit_text("untouched draft");

    // Open Ctrl+R
    assert_eq!(
        key(&mut ed, "r", true, false, false, None, "pwsh"),
        WarpInputAction::Consumed
    );
    assert!(ed.reverse_search().open);
    assert_eq!(ed.reverse_search().matches.len(), 5);

    // Filter with "cargo" -> 3 matches, newest first
    ed.commit_text("cargo");
    assert_eq!(ed.reverse_search().matches.len(), 3);
    assert_eq!(
        ed.reverse_search().selected_match().map(|m| m.command.as_str()),
        Some("cargo clippy --workspace")
    );

    // Ctrl+R again cycles to next older match ("cargo test -p wmux-app")
    key(&mut ed, "r", true, false, false, None, "pwsh");
    assert_eq!(
        ed.reverse_search().selected_match().map(|m| m.command.as_str()),
        Some("cargo test -p wmux-app")
    );

    // Escape cancels without modifying original draft
    key(&mut ed, "escape", false, false, false, None, "pwsh");
    assert!(!ed.reverse_search().open);
    assert_eq!(ed.text(), "untouched draft");

    // Open again, fuzzy match "dcup" -> matches "docker compose up -d", Enter accepts
    key(&mut ed, "r", true, false, false, None, "pwsh");
    ed.commit_text("dcup");
    assert_eq!(
        ed.reverse_search().selected_match().map(|m| m.command.as_str()),
        Some("docker compose up -d")
    );
    key(&mut ed, "enter", false, false, false, None, "pwsh");
    assert!(!ed.reverse_search().open);
    assert_eq!(ed.text(), "docker compose up -d");
}

#[test]
fn tab_completion_filesystem_subcommands_history_and_bounded_large_dir() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir(tmp.path().join("src")).unwrap();
    fs::create_dir(tmp.path().join("My Docs")).unwrap();
    fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(tmp.path().join("Cargo.lock"), "").unwrap();
    fs::write(tmp.path().join(".env"), "SECRET=1\n").unwrap();
    fs::write(tmp.path().join("src").join("main.rs"), "fn main() {}\n").unwrap();

    // 1. Directory with space is quoted and gets trailing separator
    let mut ed = WarpInputState::new();
    ed.commit_text("cd My");
    key(&mut ed, "tab", false, false, false, Some(tmp.path()), "pwsh");
    assert_eq!(ed.text(), "cd \"My Docs\\\"");

    // 2. Bash/WSL uses forward slash separator
    let mut ed_bash = WarpInputState::new();
    ed_bash.commit_text("ls sr");
    key(
        &mut ed_bash,
        "tab",
        false,
        false,
        false,
        Some(tmp.path()),
        "git-bash",
    );
    assert_eq!(ed_bash.text(), "ls src/");

    // Nested file completion inside src/
    ed_bash.commit_text("ma");
    key(
        &mut ed_bash,
        "tab",
        false,
        false,
        false,
        Some(tmp.path()),
        "git-bash",
    );
    assert_eq!(ed_bash.text(), "ls src/main.rs");

    // 3. Multiple matches open popup; Down/Tab cycles, Enter accepts, Esc dismisses
    let mut ed_multi = WarpInputState::new();
    ed_multi.commit_text("cat Car");
    key(
        &mut ed_multi,
        "tab",
        false,
        false,
        false,
        Some(tmp.path()),
        "git-bash",
    );
    assert!(ed_multi.completion().open);
    assert_eq!(ed_multi.completion().items.len(), 2);
    assert_eq!(ed_multi.completion().items[0].label, "Cargo.lock");
    assert_eq!(ed_multi.completion().items[1].label, "Cargo.toml");

    // Down selects Cargo.toml, Enter applies it
    key(
        &mut ed_multi,
        "down",
        false,
        false,
        false,
        Some(tmp.path()),
        "git-bash",
    );
    key(
        &mut ed_multi,
        "enter",
        false,
        false,
        false,
        Some(tmp.path()),
        "git-bash",
    );
    assert!(!ed_multi.completion().open);
    assert_eq!(ed_multi.text(), "cat Cargo.toml");

    // 4. Hidden files only appear when prefix starts with '.'
    let normal_items = compute_completions("cat ", 4, Some(tmp.path()), "git-bash", &[]);
    assert!(!normal_items.iter().any(|i| i.label == ".env"));
    let dot_items = compute_completions("cat .", 5, Some(tmp.path()), "git-bash", &[]);
    assert!(dot_items.iter().any(|i| i.label == ".env"));

    // 5. CLI subcommands + History completions
    let mut ed_cli = WarpInputState::new();
    ed_cli.seed_history(["git checkout main", "git status -sb"]);
    ed_cli.commit_text("git ch");
    key(&mut ed_cli, "tab", false, false, false, None, "pwsh");
    assert!(ed_cli.completion().open);
    assert!(
        ed_cli
            .completion()
            .items
            .iter()
            .any(|i| i.kind == CompletionKind::Subcommand && i.label == "checkout")
    );
    assert!(
        ed_cli
            .completion()
            .items
            .iter()
            .any(|i| i.kind == CompletionKind::History && i.label == "git checkout main")
    );
    // Esc dismisses without mutating buffer
    key(&mut ed_cli, "escape", false, false, false, None, "pwsh");
    assert!(!ed_cli.completion().open);
    assert_eq!(ed_cli.text(), "git ch");

    // 6. Bounded read on huge directory (>300 files) stays fast and capped
    let huge = TempDir::new().unwrap();
    for i in 0..320 {
        fs::write(huge.path().join(format!("file_{i:03}.txt")), "").unwrap();
    }
    let items = compute_completions("ls file_", 8, Some(huge.path()), "git-bash", &[]);
    assert!(!items.is_empty());
    assert!(items.len() <= 20);
}

#[test]
fn ime_preedit_and_commit_flow() {
    let mut ed = WarpInputState::new();
    ed.commit_text("echo ");
    ed.set_ime_preedit(Some("nihao".to_string()));
    assert_eq!(ed.ime_preedit(), Some("nihao"));

    // Printable keys yield PassToIme so Win32/GPUI IME processes them
    assert_eq!(
        key(&mut ed, "a", false, false, false, None, "pwsh"),
        WarpInputAction::PassToIme
    );

    // Global shortcuts not owned by editor return Ignored
    assert_eq!(
        key(&mut ed, "p", true, false, true, None, "pwsh"),
        WarpInputAction::Ignored
    );
    assert_eq!(
        key(&mut ed, "left", false, true, false, None, "pwsh"),
        WarpInputAction::Ignored
    );

    // Committing IME text clears preedit and inserts CJK text
    ed.commit_text("你好");
    assert_eq!(ed.ime_preedit(), None);
    assert_eq!(ed.text(), "echo 你好");
}

#[test]
fn shell_submission_formatting_avoids_crlf_and_handles_multiline() {
    // Empty / whitespace-only -> empty bytes
    assert!(format_submission_for_shell("   \r\n  ", "pwsh").is_empty());

    // Single-line across all shells ends with single '\r' and NEVER contains "\r\n"
    for shell in ["pwsh", "powershell", "git-bash", "wsl-ubuntu", "cmd"] {
        let bytes = format_submission_for_shell("git status\r\n", shell);
        assert_eq!(bytes, b"git status\r", "shell={shell}");
        assert!(!bytes.windows(2).any(|w| w == b"\r\n"));
    }

    // Multi-line PowerShell: joins statements safely, strips backtick continuation & comment lines
    let ps = format_submission_for_shell(
        "$x = 1\n# comment\nGet-ChildItem `\n  -Name\nWrite-Host $x",
        "pwsh",
    );
    assert_eq!(
        String::from_utf8(ps).unwrap(),
        "$x = 1; Get-ChildItem -Name; Write-Host $x\r"
    );

    // Multi-line PowerShell here-string preserves LF without inserting CRLF
    let ps_here = format_submission_for_shell("$s = @\"\nhello\n\"@", "powershell");
    assert_eq!(
        String::from_utf8(ps_here.clone()).unwrap(),
        "$s = @\"\nhello\n\"@\r"
    );
    assert!(!ps_here.windows(2).any(|w| w == b"\r\n"));

    // Multi-line Bash / WSL without bracketed paste
    let bash = format_submission_for_shell("echo one\necho two \\\n  three", "git-bash");
    assert_eq!(
        String::from_utf8(bash).unwrap(),
        "echo one; echo two three\r"
    );

    // Multi-line Bash / WSL with bracketed paste enabled
    let bash_bp = format_submission_for_shell_with_options("echo a\necho b", "wsl-ubuntu", true);
    assert_eq!(bash_bp, b"\x1b[200~echo a\necho b\x1b[201~\r");

    // Multi-line CMD joins with ` & ` and strips `^` continuation
    let cmd = format_submission_for_shell("echo one ^\n  two\ndir", "cmd");
    assert_eq!(String::from_utf8(cmd).unwrap(), "echo one two & dir\r");
}

#[test]
fn syntax_highlighting_and_idle_only_mode_guard() {
    let spans = tokenize_command_line("git commit -m \"feat: warp\" | grep $HOME # note", true);
    let kinds: Vec<CommandTokenKind> = spans
        .iter()
        .filter(|s| {
            !matches!(
                s.kind,
                CommandTokenKind::Plain
            ) || !"git commit -m \"feat: warp\" | grep $HOME # note"[s.range.clone()]
                .trim()
                .is_empty()
        })
        .map(|s| s.kind)
        .collect();
    assert_eq!(
        kinds,
        vec![
            CommandTokenKind::Command,   // git
            CommandTokenKind::Plain,     // commit
            CommandTokenKind::Flag,      // -m
            CommandTokenKind::StringLit, // "feat: warp"
            CommandTokenKind::Operator,  // |
            CommandTokenKind::Command,   // grep
            CommandTokenKind::Variable,  // $HOME
            CommandTokenKind::Comment,   // # note
        ]
    );

    // Active ONLY when idle at prompt in Blocks mode
    assert!(should_use_warp_input(
        PaneViewMode::Blocks,
        false,
        false,
        false,
        false
    ));
    // Inactive for Running block, Alt-Screen, Classic mode, fullscreen, or raw PTY override
    assert!(!should_use_warp_input(
        PaneViewMode::Blocks,
        true,
        false,
        false,
        false
    ));
    assert!(!should_use_warp_input(
        PaneViewMode::Blocks,
        false,
        true,
        false,
        false
    ));
    assert!(!should_use_warp_input(
        PaneViewMode::Blocks,
        false,
        false,
        true,
        false
    ));
    assert!(!should_use_warp_input(
        PaneViewMode::Blocks,
        false,
        false,
        false,
        true
    ));
    assert!(!should_use_warp_input(
        PaneViewMode::Classic,
        false,
        false,
        false,
        false
    ));
}

#[test]
fn mouse_geometry_hit_testing_handles_multiline_and_cjk_widths() {
    // Line 0: "ab" (bytes 0..2), Line 1: "你好" (bytes 3..9, 3 bytes per char, 16px wide each)
    let geom = WarpInputGeometry {
        lines: vec![
            WarpLineGeometry {
                line_idx: 0,
                line_byte_start: 0,
                line_byte_end: 2,
                origin_x: 100.0,
                origin_y: 500.0,
                line_height: 20.0,
                byte_x: vec![(0, 0.0), (1, 8.0), (2, 16.0)],
            },
            WarpLineGeometry {
                line_idx: 1,
                line_byte_start: 3,
                line_byte_end: 9,
                origin_x: 100.0,
                origin_y: 520.0,
                line_height: 20.0,
                byte_x: vec![(0, 0.0), (3, 16.0), (6, 32.0)],
            },
        ],
        caret_bounds: None,
    };

    // Click near start/mid/end of line 0
    assert_eq!(geom.hit_test_point(95.0, 505.0), Some(0));
    assert_eq!(geom.hit_test_point(106.0, 505.0), Some(1));
    assert_eq!(geom.hit_test_point(130.0, 505.0), Some(2));

    // Click on line 1 CJK characters hits exact UTF-8 char boundaries (3, 6, 9)
    assert_eq!(geom.hit_test_point(104.0, 525.0), Some(3));
    assert_eq!(geom.hit_test_point(112.0, 525.0), Some(6));
    assert_eq!(geom.hit_test_point(128.0, 525.0), Some(9));
}

#[test]
fn unclosed_quote_guard_prevents_silent_continuation_trap_and_allows_fix_or_force_submit() {
    use wmux_app::ui::warp_input::{
        detect_shell_continuation_prompt, detect_unclosed_shell_delimiter,
    };
    use wmux_protocol::model::{
        CellFlags, CursorSnapshot, PaneId, Rgb, TerminalCell, TerminalScreen,
    };

    // Unclosed quote typo (`E"` instead of `E:`) is detected across shells.
    assert_eq!(
        detect_unclosed_shell_delimiter("E\"", "powershell"),
        Some("双引号 \"")
    );
    assert_eq!(detect_unclosed_shell_delimiter("E:", "powershell"), None);
    assert_eq!(
        detect_unclosed_shell_delimiter("Write-Output \"hello\"", "powershell"),
        None
    );
    assert_eq!(
        detect_unclosed_shell_delimiter("if ($true) {", "powershell"),
        Some("花括号 {")
    );

    // First Enter on `E"` pauses with inline warning & keeps text editable; fixing to `E:` submits cleanly.
    let mut ed = WarpInputState::new();
    ed.commit_text("E\"");
    assert_eq!(
        key(&mut ed, "enter", false, false, false, None, "powershell"),
        WarpInputAction::Consumed
    );
    assert_eq!(ed.text(), "E\"");
    assert!(ed.submit_warning.is_some());

    // Editing clears warning and submits immediately on Enter.
    ed.backspace();
    assert!(ed.submit_warning.is_none());
    ed.commit_text(":");
    assert_eq!(
        key(&mut ed, "enter", false, false, false, None, "powershell"),
        WarpInputAction::SubmitCommand("E:".to_string())
    );

    // Pressing Enter twice on an unchanged unclosed quote force-submits if intentional.
    ed.commit_text("E\"");
    assert_eq!(
        key(&mut ed, "enter", false, false, false, None, "powershell"),
        WarpInputAction::Consumed
    );
    assert_eq!(
        key(&mut ed, "enter", false, false, false, None, "powershell"),
        WarpInputAction::SubmitCommand("E\"".to_string())
    );

    // Continuation prompt detection catches PowerShell `>> ` while ignoring normal `PS E:\> `.
    let make_screen = |lines: &[&str], cursor_row: u16| -> TerminalScreen {
        let rows_data = lines
            .iter()
            .map(|line| {
                line.chars()
                    .map(|ch| TerminalCell {
                        ch,
                        fg: Rgb::new(255, 255, 255),
                        bg: Rgb::new(0, 0, 0),
                        flags: CellFlags::default(),
                    })
                    .collect()
            })
            .collect();
        TerminalScreen {
            pane_id: PaneId::new(),
            cols: 80,
            rows: lines.len() as u16,
            seq: 1,
            title: String::new(),
            display_offset: 0,
            history_size: 0,
            alt_screen: false,
            bracketed_paste: false,
            active_start_row: None,
            cursor: CursorSnapshot {
                col: 3,
                row: cursor_row,
                visible: true,
            },
            rows_data,
        }
    };

    let cont_screen = make_screen(&[r#"PS D:\> E""#, ">> "], 1);
    let preview = detect_shell_continuation_prompt(&cont_screen)
        .expect("PowerShell `>> ` continuation prompt must be detected");
    assert!(preview.contains(">>"));

    let normal_screen = make_screen(&[r"PS E:\> "], 0);
    assert_eq!(detect_shell_continuation_prompt(&normal_screen), None);
}
