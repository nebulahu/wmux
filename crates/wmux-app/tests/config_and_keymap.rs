use wmux_app::config::{AppAction, AppConfig, KeyOutcome, KeyStroke, KeymapRouter, Modifiers};
use wmux_protocol::layout::Direction;

#[test]
fn default_mac_style_shortcuts_map_actions_and_do_not_hijack_ctrl_b() {
    let config = AppConfig::default();
    let mut router = KeymapRouter::new(&config);

    // Default mode: Ctrl+B passes straight through to terminal (e.g. remote tmux / bash).
    let ctrl_b = KeyStroke::new("b", Modifiers::CTRL);
    assert_eq!(router.handle_key(&ctrl_b), KeyOutcome::PassThrough);

    // Mac-style direct shortcuts work immediately.
    assert_eq!(
        router.handle_key(&KeyStroke::new("d", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::SplitRight)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("e", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::SplitDown)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("z", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::ToggleZoom)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("left", Modifiers::ALT)),
        KeyOutcome::Action(AppAction::FocusDirection(Direction::Left))
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("2", Modifiers::ALT)),
        KeyOutcome::Action(AppAction::SelectWorkspace(1))
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("h", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::ToggleHelp)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("tab", Modifiers::CTRL)),
        KeyOutcome::Action(AppAction::NextTab)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("tab", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::PrevTab)
    );
}

#[test]
fn opt_in_tmux_prefix_mode_dispatches_chords_and_double_prefix_sends_literal() {
    let toml_src = r#"
        tmux_prefix = "ctrl-b"

        [keybindings]
        new_workspace = "ctrl+alt+n"
    "#;
    let config = AppConfig::from_toml(toml_src).unwrap();
    let mut router = KeymapRouter::new(&config);

    // Custom override works.
    assert_eq!(
        router.handle_key(&KeyStroke::new("n", Modifiers::CTRL | Modifiers::ALT)),
        KeyOutcome::Action(AppAction::NewWorkspace)
    );

    // Arm prefix with Ctrl+B, then `%` -> SplitRight.
    assert_eq!(
        router.handle_key(&KeyStroke::new("b", Modifiers::CTRL)),
        KeyOutcome::ConsumedPrefix
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("%", Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::SplitRight)
    );

    // Arm prefix then `"` -> SplitDown.
    assert_eq!(
        router.handle_key(&KeyStroke::new("b", Modifiers::CTRL)),
        KeyOutcome::ConsumedPrefix
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("\"", Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::SplitDown)
    );

    // Arm prefix then `?` -> ToggleHelp.
    assert_eq!(
        router.handle_key(&KeyStroke::new("b", Modifiers::CTRL)),
        KeyOutcome::ConsumedPrefix
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("?", Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::ToggleHelp)
    );

    // Arm prefix then Ctrl+B again -> pass through literal Ctrl+B to nested tmux!
    assert_eq!(
        router.handle_key(&KeyStroke::new("b", Modifiers::CTRL)),
        KeyOutcome::ConsumedPrefix
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("b", Modifiers::CTRL)),
        KeyOutcome::PassThrough
    );
}

#[test]
fn startup_guide_setting_defaults_true_and_updates_toml_preserving_keybindings() {
    assert!(AppConfig::default().show_guide_on_startup);
    assert_eq!(
        AppConfig::default().shortcut_label("toggle_help", "ctrl+shift+h"),
        "Ctrl+Shift+H"
    );

    let unique = format!(
        "wmux-cfg-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    let path = dir.join("config.toml");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        &path,
        "# user comment\nfont_size = 15.0\n\n[keybindings]\nsplit_right = \"ctrl+alt+d\"\n",
    )
    .unwrap();

    AppConfig::set_show_guide_on_startup_at(&path, false).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("# user comment"));
    let parsed = AppConfig::from_toml(&raw).unwrap();
    assert!(!parsed.show_guide_on_startup);
    assert_eq!(parsed.font_size, 15.0);
    assert_eq!(
        parsed.shortcut_label("split_right", "ctrl+shift+d"),
        "Ctrl+Alt+D"
    );

    AppConfig::set_show_guide_on_startup_at(&path, true).unwrap();
    let parsed_again = AppConfig::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(parsed_again.show_guide_on_startup);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v04_shortcuts_themes_persistence_and_command_palette_fuzzy_matching() {
    use wmux_app::ui::command_palette::{
        CommandPaletteState, PaletteCommand, PaletteEntry, PaletteKeyOutcome, fuzzy_score,
    };
    use wmux_app::ui::theme::{Theme, ThemeId};
    use wmux_protocol::model::Rgb;

    // 1. New v0.4 shortcuts map cleanly (FindInPane, CommandPalette, ToggleBroadcastInput).
    let cfg = AppConfig::default();
    let mut router = KeymapRouter::new(&cfg);
    assert_eq!(
        router.handle_key(&KeyStroke::new("f", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::FindInPane)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("p", Modifiers::CTRL | Modifiers::SHIFT)),
        KeyOutcome::Action(AppAction::CommandPalette)
    );
    assert_eq!(
        router.handle_key(&KeyStroke::new("b", Modifiers::CTRL | Modifiers::ALT)),
        KeyOutcome::Action(AppAction::ToggleBroadcastInput)
    );

    // 2. Theme switching, light-theme default foreground contrast, and TOML persistence.
    assert_eq!(ThemeId::parse("catppuccin-mocha"), ThemeId::CatppuccinMocha);
    assert_eq!(ThemeId::parse("github_light"), ThemeId::GitHubLight);
    Theme::set_active(ThemeId::GitHubLight);
    assert!(Theme::active().is_light());
    assert_eq!(
        Theme::terminal_fg(Rgb::new(226, 232, 240)),
        Theme::text_primary()
    );
    Theme::set_active(ThemeId::DefaultDark);

    let unique = format!(
        "wmux-theme-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    let path = dir.join("config.toml");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&path, "font_size = 15.0\n\n[ai]\nmodel = \"qwen-plus\"\n").unwrap();
    AppConfig::save_theme_at(&path, "tokyo_night").unwrap();
    let loaded = AppConfig::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(loaded.theme, "tokyo_night");
    assert_eq!(loaded.font_size, 15.0);
    assert_eq!(loaded.ai.model, "qwen-plus");
    let _ = std::fs::remove_dir_all(&dir);

    // 3. Command palette fuzzy scoring & keyboard navigation.
    let s_exact = fuzzy_score("tokyo", "切换配色主题: Tokyo Night").unwrap();
    let s_subseq = fuzzy_score("tn", "切换配色主题: Tokyo Night").unwrap();
    assert!(s_exact > s_subseq);
    assert!(fuzzy_score("zzz_no_match", "Tokyo Night").is_none());

    let mut palette = CommandPaletteState::default();
    palette.open_with_entries(vec![
        PaletteEntry {
            badge: "动作",
            title: "搜索当前终端历史".to_string(),
            subtitle: String::new(),
            shortcut: Some("Ctrl+Shift+F".to_string()),
            command: PaletteCommand::PerformAction(AppAction::FindInPane),
        },
        PaletteEntry {
            badge: "主题",
            title: "切换配色主题: Tokyo Night".to_string(),
            subtitle: "tokyo_night".to_string(),
            shortcut: None,
            command: PaletteCommand::SelectTheme(ThemeId::TokyoNight),
        },
    ]);
    palette.commit_text("tokyo");
    assert_eq!(palette.filtered_indices.len(), 1);
    assert_eq!(
        palette.handle_key("enter", false, false),
        PaletteKeyOutcome::Execute(PaletteCommand::SelectTheme(ThemeId::TokyoNight))
    );
}
