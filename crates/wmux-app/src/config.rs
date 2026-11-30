use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ops::{BitOr, BitOrAssign};
use std::path::{Path, PathBuf};
use wmux_protocol::layout::Direction;
use wmux_protocol::model::ShellProfile;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const CTRL: Self = Self(1 << 0);
    pub const SHIFT: Self = Self(1 << 1);
    pub const ALT: Self = Self(1 << 2);
    pub const META: Self = Self(1 << 3);

    pub fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for Modifiers {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Modifiers {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyStroke {
    pub key: String,
    pub modifiers: Modifiers,
}

impl KeyStroke {
    pub fn new(key: impl Into<String>, modifiers: Modifiers) -> Self {
        Self {
            key: key.into().to_ascii_lowercase(),
            modifiers,
        }
    }

    pub fn parse(spec: &str) -> Option<Self> {
        let mut mods = Modifiers::NONE;
        let mut key_part: Option<String> = None;
        for token in spec.split(['+', '-']) {
            let trimmed = token.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                continue;
            }
            match trimmed.as_str() {
                "ctrl" | "control" => mods |= Modifiers::CTRL,
                "shift" => mods |= Modifiers::SHIFT,
                "alt" | "opt" | "option" => mods |= Modifiers::ALT,
                "cmd" | "meta" | "super" | "win" => mods |= Modifiers::META,
                other => key_part = Some(other.to_string()),
            }
        }
        key_part.map(|key| Self {
            key,
            modifiers: mods,
        })
    }

    pub fn format_display(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.contains(Modifiers::CTRL) {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers.contains(Modifiers::ALT) {
            parts.push("Alt".to_string());
        }
        if self.modifiers.contains(Modifiers::SHIFT) {
            parts.push("Shift".to_string());
        }
        if self.modifiers.contains(Modifiers::META) {
            parts.push("Win".to_string());
        }
        let key_label = match self.key.as_str() {
            "left" | "arrowleft" => "←".to_string(),
            "right" | "arrowright" => "→".to_string(),
            "up" | "arrowup" => "↑".to_string(),
            "down" | "arrowdown" => "↓".to_string(),
            "escape" => "Esc".to_string(),
            "enter" => "Enter".to_string(),
            "space" => "Space".to_string(),
            "tab" => "Tab".to_string(),
            other if other.len() == 1 => other.to_ascii_uppercase(),
            other if other.starts_with('f') && other[1..].chars().all(|c| c.is_ascii_digit()) => {
                other.to_ascii_uppercase()
            }
            other => other.to_string(),
        };
        parts.push(key_label);
        parts.join("+")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    SplitRight,
    SplitDown,
    NewTab,
    NextTab,
    PrevTab,
    NewWorkspace,
    ClosePane,
    ToggleZoom,
    ToggleSidebar,
    ToggleHelp,
    FocusDirection(Direction),
    SelectWorkspace(usize),
    Copy,
    Paste,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOutcome {
    Action(AppAction),
    ConsumedPrefix,
    PassThrough,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub font_family: String,
    pub font_size: f32,
    pub line_height: f32,
    /// Show the quick-start and shortcut guide modal when opening the GUI window.
    pub show_guide_on_startup: bool,
    pub default_shell: Option<String>,
    /// Optional default working directory for new workspaces (defaults to user home directory).
    pub default_cwd: Option<String>,
    /// Optional tmux prefix chord, e.g. `"ctrl-b"` or `"ctrl-a"`. Disabled (`None`) by default.
    pub tmux_prefix: Option<String>,
    pub keybindings: HashMap<String, String>,
    pub profiles: Vec<ShellProfile>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            font_family: "Cascadia Mono".to_string(),
            font_size: 14.0,
            line_height: 1.35,
            show_guide_on_startup: true,
            default_shell: None,
            default_cwd: None,
            tmux_prefix: None,
            keybindings: HashMap::new(),
            profiles: Vec::new(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("wmux")
            .join("config.toml")
    }

    pub fn from_toml(src: &str) -> Result<Self> {
        Ok(toml::from_str(src)?)
    }

    pub fn load_or_create_default() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(cfg) = Self::from_toml(&raw)
        {
            return cfg;
        }
        let cfg = Self::default();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, DEFAULT_CONFIG_TEMPLATE);
        cfg
    }

    pub fn shortcut_label(&self, name: &str, default_spec: &str) -> String {
        let spec = self
            .keybindings
            .get(name)
            .map(|s| s.as_str())
            .unwrap_or(default_spec);
        KeyStroke::parse(spec)
            .map(|ks| ks.format_display())
            .unwrap_or_else(|| spec.to_string())
    }

    pub fn tmux_prefix_label(&self) -> Option<String> {
        self.tmux_prefix
            .as_deref()
            .and_then(KeyStroke::parse)
            .map(|ks| ks.format_display())
    }

    pub fn save_show_guide_on_startup(enabled: bool) -> Result<()> {
        Self::set_show_guide_on_startup_at(&Self::config_path(), enabled)
    }

    /// Updates `show_guide_on_startup` in a TOML config file while preserving comments and other keys.
    pub fn set_show_guide_on_startup_at(path: &Path, enabled: bool) -> Result<()> {
        let existing = std::fs::read_to_string(path)
            .unwrap_or_else(|_| DEFAULT_CONFIG_TEMPLATE.to_string());
        let assignment = format!("show_guide_on_startup = {enabled}");
        let mut lines: Vec<String> = existing.lines().map(ToString::to_string).collect();

        let mut updated = false;
        let mut in_root_table = true;
        let mut first_table_idx: Option<usize> = None;

        for (idx, line) in lines.iter_mut().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && !trimmed.starts_with("[[") {
                if first_table_idx.is_none() {
                    first_table_idx = Some(idx);
                }
                in_root_table = false;
                continue;
            }
            if !in_root_table {
                continue;
            }
            let uncommented = trimmed.trim_start_matches('#').trim_start();
            if let Some(rest) = uncommented.strip_prefix("show_guide_on_startup")
                && rest.trim_start().starts_with('=')
            {
                *line = assignment.clone();
                updated = true;
                break;
            }
        }

        if !updated {
            match first_table_idx {
                Some(idx) => lines.insert(idx, assignment),
                None => lines.push(assignment),
            }
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = lines.join("\n");
        out.push('\n');
        std::fs::write(path, out)?;
        Ok(())
    }
}

const DEFAULT_CONFIG_TEMPLATE: &str = r#"# wmux configuration
font_family = "Cascadia Mono"
font_size = 14.0
line_height = 1.35

# Show quick-start & shortcut guide when opening the window:
show_guide_on_startup = true

# Default working directory for new workspaces (defaults to your user home directory):
# default_cwd = "E:\\Projects"

# Uncomment to enable classic tmux prefix mode ("ctrl-b" or "ctrl-a"):
# tmux_prefix = "ctrl-b"

[keybindings]
# split_right = "ctrl+shift+d"
# split_down = "ctrl+shift+e"
# new_tab = "ctrl+shift+t"
# new_workspace = "ctrl+shift+n"
# close_pane = "ctrl+shift+w"
# toggle_zoom = "ctrl+shift+z"
# toggle_sidebar = "ctrl+shift+b"
# toggle_help = "ctrl+shift+h"
# copy = "ctrl+shift+c"
# paste = "ctrl+shift+v"
"#;

pub struct KeymapRouter {
    direct: HashMap<KeyStroke, AppAction>,
    tmux_prefix: Option<KeyStroke>,
    prefix_armed: bool,
}

impl KeymapRouter {
    pub fn new(config: &AppConfig) -> Self {
        let mut direct = HashMap::new();
        let defaults: [(&str, &str, AppAction); 16] = [
            ("split_right", "ctrl+shift+d", AppAction::SplitRight),
            ("split_down", "ctrl+shift+e", AppAction::SplitDown),
            ("new_tab", "ctrl+shift+t", AppAction::NewTab),
            ("next_tab", "ctrl+tab", AppAction::NextTab),
            ("prev_tab", "ctrl+shift+tab", AppAction::PrevTab),
            ("new_workspace", "ctrl+shift+n", AppAction::NewWorkspace),
            ("close_pane", "ctrl+shift+w", AppAction::ClosePane),
            ("toggle_zoom", "ctrl+shift+z", AppAction::ToggleZoom),
            ("toggle_sidebar", "ctrl+shift+b", AppAction::ToggleSidebar),
            ("toggle_help", "ctrl+shift+h", AppAction::ToggleHelp),
            ("copy", "ctrl+shift+c", AppAction::Copy),
            ("paste", "ctrl+shift+v", AppAction::Paste),
            ("focus_left", "alt+left", AppAction::FocusDirection(Direction::Left)),
            ("focus_right", "alt+right", AppAction::FocusDirection(Direction::Right)),
            ("focus_up", "alt+up", AppAction::FocusDirection(Direction::Up)),
            ("focus_down", "alt+down", AppAction::FocusDirection(Direction::Down)),
        ];

        for (name, default_spec, action) in defaults {
            let spec = config
                .keybindings
                .get(name)
                .map(|s| s.as_str())
                .unwrap_or(default_spec);
            if let Some(stroke) = KeyStroke::parse(spec) {
                direct.insert(stroke, action);
            }
        }

        for idx in 0..9usize {
            let key = (idx + 1).to_string();
            direct.insert(
                KeyStroke::new(key, Modifiers::ALT),
                AppAction::SelectWorkspace(idx),
            );
        }

        let tmux_prefix = config.tmux_prefix.as_deref().and_then(KeyStroke::parse);

        Self {
            direct,
            tmux_prefix,
            prefix_armed: false,
        }
    }

    pub fn is_prefix_armed(&self) -> bool {
        self.prefix_armed
    }

    pub fn handle_key(&mut self, stroke: &KeyStroke) -> KeyOutcome {
        if self.prefix_armed {
            self.prefix_armed = false;
            if self.tmux_prefix.as_ref() == Some(stroke) {
                return KeyOutcome::PassThrough;
            }
            return match stroke.key.as_str() {
                "%" => KeyOutcome::Action(AppAction::SplitRight),
                "\"" => KeyOutcome::Action(AppAction::SplitDown),
                "c" => KeyOutcome::Action(AppAction::NewTab),
                "z" => KeyOutcome::Action(AppAction::ToggleZoom),
                "x" => KeyOutcome::Action(AppAction::ClosePane),
                "?" => KeyOutcome::Action(AppAction::ToggleHelp),
                "left" => KeyOutcome::Action(AppAction::FocusDirection(Direction::Left)),
                "right" => KeyOutcome::Action(AppAction::FocusDirection(Direction::Right)),
                "up" => KeyOutcome::Action(AppAction::FocusDirection(Direction::Up)),
                "down" => KeyOutcome::Action(AppAction::FocusDirection(Direction::Down)),
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => {
                    let idx = stroke.key.parse::<usize>().unwrap_or(1) - 1;
                    KeyOutcome::Action(AppAction::SelectWorkspace(idx))
                }
                _ => KeyOutcome::PassThrough,
            };
        }

        if self.tmux_prefix.as_ref() == Some(stroke) {
            self.prefix_armed = true;
            return KeyOutcome::ConsumedPrefix;
        }

        if let Some(action) = self.direct.get(stroke).copied() {
            return KeyOutcome::Action(action);
        }

        KeyOutcome::PassThrough
    }
}
