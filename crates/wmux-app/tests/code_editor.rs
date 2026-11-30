use std::path::Path;
use wmux_app::ui::code_editor::{
    CodeEditorState, CodeLanguage, EditorKeyOutcome, EditorOverlayMode, TokenKind, detect_language,
    highlight_line,
};

#[test]
fn detects_common_code_languages_and_highlights_keywords_strings_numbers_and_comments() {
    assert_eq!(detect_language(Path::new("src/main.rs")), CodeLanguage::Rust);
    assert_eq!(detect_language(Path::new("app/index.tsx")), CodeLanguage::JavaScript);
    assert_eq!(detect_language(Path::new("scripts/run.py")), CodeLanguage::Python);
    assert_eq!(detect_language(Path::new("Cargo.toml")), CodeLanguage::Toml);
    assert_eq!(detect_language(Path::new("data.json")), CodeLanguage::Json);
    assert_eq!(detect_language(Path::new("notes.unknown")), CodeLanguage::PlainText);

    // Rust line with keyword, type, string, number, and comment.
    let rust_line = r#"let count: usize = 42; // 注释 "not string""#;
    let spans = highlight_line(CodeLanguage::Rust, rust_line);
    let reconstructed: String = spans.iter().map(|s| &rust_line[s.range.clone()]).collect();
    assert_eq!(reconstructed, rust_line);
    assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword && &rust_line[s.range.clone()] == "let"));
    assert!(spans.iter().any(|s| s.kind == TokenKind::Type && &rust_line[s.range.clone()] == "usize"));
    assert!(spans.iter().any(|s| s.kind == TokenKind::Number && &rust_line[s.range.clone()] == "42"));
    assert!(spans.iter().any(|s| s.kind == TokenKind::Comment && &rust_line[s.range.clone()] == r#"// 注释 "not string""#));

    // Python line with keyword, string, and hash comment.
    let py_line = r#"def greet(): return "你好" # comment"#;
    let py_spans = highlight_line(CodeLanguage::Python, py_line);
    let py_reconstructed: String = py_spans.iter().map(|s| &py_line[s.range.clone()]).collect();
    assert_eq!(py_reconstructed, py_line);
    assert!(py_spans.iter().any(|s| s.kind == TokenKind::Keyword && &py_line[s.range.clone()] == "def"));
    assert!(py_spans.iter().any(|s| s.kind == TokenKind::String && &py_line[s.range.clone()] == "\"你好\""));
    assert!(py_spans.iter().any(|s| s.kind == TokenKind::Comment && &py_line[s.range.clone()] == "# comment"));
}

#[test]
fn opens_edits_utf8_text_moves_cursor_and_saves_file_preserving_line_endings() {
    let unique = format!(
        "wmux-editor-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    let file_path = dir.join("demo.rs");
    std::fs::write(&file_path, "fn main() {\r\n    println!(\"hi\");\r\n}\r\n").unwrap();

    let mut editor = CodeEditorState::open_file(&file_path, Some(2)).unwrap();
    assert_eq!(editor.language(), CodeLanguage::Rust);
    assert_eq!(editor.cursor(), (1, 0)); // 1-based line 2 -> 0-based index 1
    assert!(!editor.is_dirty());

    // Move to end of line 2, press Enter, insert Chinese comment, backspace last char, then Ctrl+S.
    assert_eq!(editor.handle_key("end", false, false, false), EditorKeyOutcome::Consumed);
    assert_eq!(editor.handle_key("enter", false, false, false), EditorKeyOutcome::Consumed);
    editor.commit_text("    // 中文注释X");
    assert_eq!(editor.handle_key("backspace", false, false, false), EditorKeyOutcome::Consumed);
    assert!(editor.is_dirty());

    assert_eq!(editor.handle_key("s", true, false, false), EditorKeyOutcome::Saved);
    assert!(!editor.is_dirty());

    let saved = std::fs::read_to_string(&file_path).unwrap();
    assert_eq!(
        saved,
        "fn main() {\r\n    println!(\"hi\");\r\n    // 中文注释\r\n}\r\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn supports_ctrl_f_quick_find_navigation_and_ctrl_g_go_to_line_clamping() {
    let unique = format!(
        "wmux-editor-find-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    let file_path = dir.join("app.ts");
    std::fs::write(
        &file_path,
        "const Alpha = 1;\nfunction run() {\n  return alpha + ALPHA;\n}\n// end\n",
    )
    .unwrap();

    let mut editor = CodeEditorState::open_file(&file_path, None).unwrap();

    // Ctrl+F enters Find mode and finds all 3 case-insensitive matches of "alpha".
    assert_eq!(editor.handle_key("f", true, false, false), EditorKeyOutcome::Consumed);
    assert_eq!(editor.overlay_mode(), EditorOverlayMode::Find);
    editor.commit_text("alpha");
    assert_eq!(editor.find_matches().len(), 3);
    assert_eq!(editor.find_active_idx(), Some(0));
    assert_eq!(editor.cursor(), (0, 6));

    // Enter advances to match 1 (line 2), Enter again advances to match 2, Shift+Enter goes back.
    editor.handle_key("enter", false, false, false);
    assert_eq!(editor.find_active_idx(), Some(1));
    assert_eq!(editor.cursor(), (2, 9));
    editor.handle_key("enter", false, false, false);
    assert_eq!(editor.find_active_idx(), Some(2));
    assert_eq!(editor.cursor(), (2, 17));
    editor.handle_key("enter", false, false, true);
    assert_eq!(editor.find_active_idx(), Some(1));

    // Esc exits Find mode without closing editor.
    assert_eq!(editor.handle_key("escape", false, false, false), EditorKeyOutcome::Consumed);
    assert_eq!(editor.overlay_mode(), EditorOverlayMode::Normal);

    // Ctrl+G enters GoToLine mode; non-digits are ignored; jumps to line 4 (0-based 3).
    assert_eq!(editor.handle_key("g", true, false, false), EditorKeyOutcome::Consumed);
    assert_eq!(editor.overlay_mode(), EditorOverlayMode::GoToLine);
    editor.commit_text("abc4");
    assert_eq!(editor.goto_input(), "4");
    editor.handle_key("enter", false, false, false);
    assert_eq!(editor.overlay_mode(), EditorOverlayMode::Normal);
    assert_eq!(editor.cursor(), (3, 0));

    // Jumping beyond total lines clamps to the last line.
    editor.handle_key("g", true, false, false);
    editor.commit_text("9999");
    editor.handle_key("enter", false, false, false);
    assert_eq!(editor.cursor(), (4, 0));

    let _ = std::fs::remove_dir_all(&dir);
}
