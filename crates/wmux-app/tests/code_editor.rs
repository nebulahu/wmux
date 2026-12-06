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

#[test]
fn code_editor_supports_selection_clipboard_mouse_drag_and_multistep_undo_redo() {
    let dir = std::env::temp_dir().join(format!("wmux-ed-v07-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file_path = dir.join("sample.rs");
    // LF line endings WITHOUT trailing newline — must be preserved on save!
    std::fs::write(&file_path, "let alpha = 1;\nlet beta = 2;\nlet gamma = 3;").unwrap();

    let mut editor = CodeEditorState::open_file(&file_path, None).unwrap();
    assert!(!editor.is_dirty());

    // 1. Shift+Right selection + copy
    for _ in 0..3 {
        editor.handle_key("right", false, false, true);
    }
    assert_eq!(editor.selected_text().as_deref(), Some("let"));
    assert_eq!(editor.copy_selection().as_deref(), Some("let"));

    // 2. Mouse drag multi-line selection + cut + paste replacement
    editor.click_at(0, 4, false, 1); // start of "alpha"
    editor.drag_to(1, 8); // end of "let beta"
    editor.end_drag();
    assert_eq!(editor.selected_text().as_deref(), Some("alpha = 1;\nlet beta"));
    assert_eq!(
        editor.cut_selection().as_deref(),
        Some("alpha = 1;\nlet beta")
    );
    assert_eq!(editor.lines(), &["let  = 2;", "let gamma = 3;"]);
    assert!(editor.is_dirty());
    assert!(editor.can_undo());

    // Paste multi-line replacement
    editor.commit_text("x = 10;\nlet y");
    assert_eq!(editor.lines(), &["let x = 10;", "let y = 2;", "let gamma = 3;"]);

    // 3. Multi-step Undo -> Redo -> Undo back to clean state
    assert_eq!(editor.handle_key("z", true, false, false), EditorKeyOutcome::Consumed);
    assert_eq!(editor.lines(), &["let  = 2;", "let gamma = 3;"]);
    assert!(editor.can_redo());

    assert_eq!(editor.handle_key("z", true, false, false), EditorKeyOutcome::Consumed);
    assert_eq!(
        editor.lines(),
        &["let alpha = 1;", "let beta = 2;", "let gamma = 3;"]
    );
    assert!(!editor.is_dirty(), "undoing back to saved revision clears dirty flag");

    // Redo via Ctrl+Y and Ctrl+Shift+Z
    assert_eq!(editor.handle_key("y", true, false, false), EditorKeyOutcome::Consumed);
    assert_eq!(editor.lines(), &["let  = 2;", "let gamma = 3;"]);
    assert_eq!(editor.handle_key("z", true, false, true), EditorKeyOutcome::Consumed);
    assert_eq!(editor.lines(), &["let x = 10;", "let y = 2;", "let gamma = 3;"]);

    // 4. Ctrl+A selects entire document; Esc clears selection without closing editor
    assert_eq!(editor.handle_key("a", true, false, false), EditorKeyOutcome::Consumed);
    assert_eq!(
        editor.selected_text().as_deref(),
        Some("let x = 10;\nlet y = 2;\nlet gamma = 3;")
    );
    assert_eq!(editor.handle_key("escape", false, false, false), EditorKeyOutcome::Consumed);
    assert!(editor.selected_text().is_none());

    // 5. Double-click selects word, triple-click selects entire line
    editor.click_at(2, 5, false, 2);
    assert_eq!(editor.selected_text().as_deref(), Some("gamma"));
    editor.click_at(2, 5, false, 3);
    assert_eq!(editor.selected_text().as_deref(), Some("let gamma = 3;"));

    // 6. Save preserves LF and no trailing newline
    assert_eq!(editor.handle_key("s", true, false, false), EditorKeyOutcome::Saved);
    let saved = std::fs::read_to_string(&file_path).unwrap();
    assert_eq!(saved, "let x = 10;\nlet y = 2;\nlet gamma = 3;");

    // 7. Read-only diff preview allows copy but refuses edit/save
    let mut ro = CodeEditorState::open_diff_preview(&file_path, "demo", "+line1\n-line2");
    assert!(ro.is_read_only());
    ro.select_all();
    assert_eq!(ro.selected_char_count(), Some("+line1\n-line2".chars().count()));
    assert_eq!(ro.copy_selection().as_deref(), Some("+line1\n-line2"));
    assert!(ro.save().is_err());

    // 8. Regression: Find matches + Ctrl+X in Find mode + deleting all lines + F3 must never panic
    editor.select_all();
    assert_eq!(
        editor.selected_char_count(),
        editor.selected_text().as_deref().map(|s| s.chars().count())
    );
    editor.handle_key("f", true, false, false);
    assert_eq!(editor.overlay_mode(), EditorOverlayMode::Find);
    editor.commit_text("gamma");
    assert_eq!(editor.find_matches().len(), 1);
    // Ctrl+X in Find mode cuts find_query, NOT the selected document behind it!
    assert_eq!(editor.cut_selection().as_deref(), Some("gamma"));
    assert_eq!(editor.find_query(), "");
    assert_eq!(editor.lines().len(), 3, "document must stay intact when cutting in Find mode");

    // Re-search "gamma", Esc to Normal, delete everything, press F3 -> must NOT panic!
    editor.commit_text("gamma");
    editor.handle_key("escape", false, false, false);
    assert_eq!(editor.overlay_mode(), EditorOverlayMode::Normal);
    editor.handle_key("a", true, false, false);
    editor.handle_key("backspace", false, false, false);
    assert_eq!(editor.lines(), &[""]);
    editor.handle_key("f3", false, false, false);
    assert_eq!(editor.cursor(), (0, 0));

    // Clicking code while in Find mode returns cleanly to Normal mode
    editor.handle_key("f", true, false, false);
    assert_eq!(editor.overlay_mode(), EditorOverlayMode::Find);
    editor.click_at(0, 0, false, 1);
    assert_eq!(editor.overlay_mode(), EditorOverlayMode::Normal);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn code_editor_highlights_yaml_powershell_sql_html_css_and_handles_large_files() {
    // YAML
    assert_eq!(detect_language(Path::new("deploy.yaml")), CodeLanguage::Yaml);
    let yaml = "enabled: true # flag";
    let ys = highlight_line(CodeLanguage::Yaml, yaml);
    assert!(ys.iter().any(|s| s.kind == TokenKind::Function && &yaml[s.range.clone()] == "enabled"));
    assert!(ys.iter().any(|s| s.kind == TokenKind::Keyword && &yaml[s.range.clone()] == "true"));
    assert!(ys.iter().any(|s| s.kind == TokenKind::Comment && &yaml[s.range.clone()] == "# flag"));

    // PowerShell / Shell
    assert_eq!(detect_language(Path::new("install.ps1")), CodeLanguage::Shell);
    let ps = "param($Version) Get-FileHash $env:PATH <# doc #>";
    let pss = highlight_line(CodeLanguage::Shell, ps);
    assert!(pss.iter().any(|s| s.kind == TokenKind::Keyword && &ps[s.range.clone()] == "param"));
    assert!(pss.iter().any(|s| s.kind == TokenKind::Type && &ps[s.range.clone()] == "$Version"));
    assert!(pss.iter().any(|s| s.kind == TokenKind::Function && &ps[s.range.clone()] == "Get-FileHash"));
    assert!(pss.iter().any(|s| s.kind == TokenKind::Type && &ps[s.range.clone()] == "$env:PATH"));
    assert!(pss.iter().any(|s| s.kind == TokenKind::Comment && &ps[s.range.clone()] == "<# doc #>"));

    // SQL
    let sql = "SELECT DISTINCT id FROM users /* note */ WHERE active = TRUE -- tail";
    let sqls = highlight_line(CodeLanguage::Sql, sql);
    assert!(sqls.iter().any(|s| s.kind == TokenKind::Keyword && &sql[s.range.clone()] == "DISTINCT"));
    assert!(sqls.iter().any(|s| s.kind == TokenKind::Comment && &sql[s.range.clone()] == "/* note */"));
    assert!(sqls.iter().any(|s| s.kind == TokenKind::Comment && &sql[s.range.clone()] == "-- tail"));

    // HTML / CSS
    let html = "<div class=\"box\"><!-- hi --></div>";
    let hs = highlight_line(CodeLanguage::Markup, html);
    assert!(hs.iter().any(|s| s.kind == TokenKind::Keyword && &html[s.range.clone()] == "div"));
    assert!(hs.iter().any(|s| s.kind == TokenKind::Comment && &html[s.range.clone()] == "<!-- hi -->"));

    let css = "@media screen { background: url(https://example.com); color: #7aa2f7; }";
    let cs = highlight_line(CodeLanguage::Markup, css);
    assert!(cs.iter().any(|s| s.kind == TokenKind::Keyword && &css[s.range.clone()] == "@media"));
    assert!(cs.iter().any(|s| s.kind == TokenKind::Number && &css[s.range.clone()] == "#7aa2f7"));
    assert!(
        !cs.iter().any(|s| s.kind == TokenKind::Comment),
        "https:// inside CSS/HTML must NOT be tokenized as a // line comment"
    );

    // Long-line guard (> 4096 bytes) falls back cleanly to single Plain span
    let huge = "a".repeat(8192);
    let huge_spans = highlight_line(CodeLanguage::Rust, &huge);
    assert_eq!(huge_spans.len(), 1);
    assert_eq!(huge_spans[0].kind, TokenKind::Plain);
}

#[test]
fn github_release_update_checker_compares_stable_semver_safely() {
    use wmux_app::update_check::{
        LATEST_RELEASE_PAGE_URL, is_newer_version, parse_github_latest_release,
        parse_stable_semver,
    };

    assert_eq!(parse_stable_semver("v0.7.0"), Some((0, 7, 0)));
    assert_eq!(parse_stable_semver("0.7.1"), Some((0, 7, 1)));
    assert_eq!(parse_stable_semver("v0.8.0-rc.1"), None);
    assert!(is_newer_version("0.7.0", "v0.7.1"));
    assert!(!is_newer_version("0.7.0", "v0.7.0"));
    assert!(!is_newer_version("0.7.0", "v0.6.9"));
    assert!(!is_newer_version("0.7.0", "v0.8.0-beta.1"));

    let valid_json = br#"{
        "tag_name": "v0.8.0",
        "draft": false,
        "prerelease": false,
        "html_url": "https://github.com/nebulahu/wmux/releases/tag/v0.8.0"
    }"#;
    let info = parse_github_latest_release("0.7.0", valid_json)
        .unwrap()
        .expect("should detect newer release");
    assert_eq!(info.latest_version, "0.8.0");
    assert_eq!(info.tag_name, "v0.8.0");
    assert_eq!(info.html_url, "https://github.com/nebulahu/wmux/releases/tag/v0.8.0");

    // Untrusted html_url falls back to canonical GitHub Releases URL
    let spoofed_json = br#"{
        "tag_name": "v0.9.0",
        "draft": false,
        "prerelease": false,
        "html_url": "https://evil.example/phish"
    }"#;
    let safe_info = parse_github_latest_release("0.7.0", spoofed_json)
        .unwrap()
        .unwrap();
    assert_eq!(safe_info.html_url, LATEST_RELEASE_PAGE_URL);

    // Build metadata is sanitized out of rendered version/tag
    let meta_json = br#"{"tag_name": "v0.9.1+build\n123", "draft": false, "prerelease": false}"#;
    let meta_info = parse_github_latest_release("0.7.0", meta_json)
        .unwrap()
        .unwrap();
    assert_eq!(meta_info.latest_version, "0.9.1");
    assert_eq!(meta_info.tag_name, "v0.9.1");

    // Draft / prerelease ignored
    let draft_json = br#"{"tag_name": "v0.9.0", "draft": true, "prerelease": false}"#;
    assert!(parse_github_latest_release("0.7.0", draft_json).unwrap().is_none());
}
