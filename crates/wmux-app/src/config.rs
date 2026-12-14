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
    ToggleAiAgentMode,
    ToggleAiAssistant,
    FindInPane,
    CommandPalette,
    ToggleBroadcastInput,
    ToggleMissionControl,
    TogglePaneViewMode,
    SelectPrevBlock,
    SelectNextBlock,
    FocusDirection(Direction),
    SelectWorkspace(usize),
    Copy,
    Paste,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiProtocol {
    #[default]
    #[serde(alias = "openai", alias = "openai_compatible")]
    OpenAiCompatible,
    #[serde(alias = "anthropic", alias = "claude")]
    AnthropicMessages,
    #[serde(alias = "google")]
    Gemini,
}

impl AiProtocol {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "OpenAI 兼容",
            Self::AnthropicMessages => "Anthropic Claude",
            Self::Gemini => "Google Gemini",
        }
    }

    pub fn as_toml_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai_compatible",
            Self::AnthropicMessages => "anthropic_messages",
            Self::Gemini => "gemini",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiModelProfile {
    pub name: String,
    #[serde(default)]
    pub protocol: AiProtocol,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default = "default_mcp_enabled")]
    pub enabled: bool,
}

fn default_mcp_enabled() -> bool {
    true
}

/// High-level operating mode of the built-in Workspace Agent.
///
/// - `Diagnose` (default): read-only Q&A & error diagnosis. Host physically withholds execution/write
///   tools from the LLM API and caps tool steps at 2 so simple errors answer immediately in 0 steps.
/// - `Execute`: explicit action mode enabling controlled command execution & file edits, capped at 6
///   steps per turn with Host-enforced reject-stops-loop safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiAgentMode {
    #[default]
    #[serde(alias = "ask", alias = "qa", alias = "readonly", alias = "chat")]
    Diagnose,
    #[serde(alias = "planning", alias = "architect")]
    Plan,
    #[serde(alias = "act", alias = "agent", alias = "run", alias = "work")]
    Execute,
}

impl AiAgentMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Diagnose => "诊断 / 问答",
            Self::Plan => "规划 / 方案",
            Self::Execute => "动手执行",
        }
    }

    pub fn as_toml_str(self) -> &'static str {
        match self {
            Self::Diagnose => "diagnose",
            Self::Plan => "plan",
            Self::Execute => "execute",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiModelRole {
    Fast,
    Plan,
    Execute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiPermissionMode {
    #[serde(alias = "ask", alias = "strict")]
    Manual,
    #[default]
    #[serde(alias = "safe", alias = "readonly")]
    AutoSafe,
    #[serde(alias = "yolo", alias = "all", alias = "auto_all", alias = "turbo")]
    FullAuto,
}

impl AiPermissionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "全手动",
            Self::AutoSafe => "自动只读",
            Self::FullAuto => "全自动",
        }
    }

    pub fn as_toml_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::AutoSafe => "auto_safe",
            Self::FullAuto => "full_auto",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Manual => Self::AutoSafe,
            Self::AutoSafe => Self::FullAuto,
            Self::FullAuto => Self::Manual,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub enabled: bool,
    #[serde(default)]
    pub protocol: AiProtocol,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub agent_mode: AiAgentMode,
    #[serde(default = "default_auto_approve_safe")]
    pub auto_approve_safe: bool,
    #[serde(default)]
    pub permission_mode: Option<AiPermissionMode>,
    #[serde(default = "default_ai_sidebar_width")]
    pub sidebar_width: u16,
    #[serde(default)]
    pub active_profile: Option<String>,
    /// Optional tiered model profile names by role (fall back to `active_profile` / default `[ai]`).
    #[serde(default)]
    pub fast_profile: Option<String>,
    #[serde(default)]
    pub plan_profile: Option<String>,
    #[serde(default)]
    pub execute_profile: Option<String>,
    /// Configurable step ceiling for `Execute` mode (defaults to `MAX_EXECUTE_AGENT_STEPS` when None,
    /// or `24` when explicitly raised via config).
    #[serde(default)]
    pub max_execute_steps: Option<usize>,
    /// Enable Active AI inline ghost-text command suggestions in `WarpInput`.
    #[serde(default = "default_ghost_suggestions")]
    pub ghost_suggestions: bool,
    #[serde(default)]
    pub profiles: Vec<AiModelProfile>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
}

fn default_auto_approve_safe() -> bool {
    true
}

fn default_ai_sidebar_width() -> u16 {
    380
}

fn default_ghost_suggestions() -> bool {
    true
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            protocol: AiProtocol::OpenAiCompatible,
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
            api_key: String::new(),
            model: "qwen-plus".to_string(),
            agent_mode: AiAgentMode::Diagnose,
            auto_approve_safe: true,
            permission_mode: None,
            sidebar_width: 380,
            active_profile: None,
            fast_profile: None,
            plan_profile: None,
            execute_profile: None,
            max_execute_steps: None,
            ghost_suggestions: true,
            profiles: Vec::new(),
            mcp_servers: Vec::new(),
        }
    }
}

impl AiConfig {
    /// Resolves the active permission tier, honoring explicit `permission_mode` while staying
    /// backward-compatible with legacy `auto_approve_safe`-only configs.
    pub fn effective_permission_mode(&self) -> AiPermissionMode {
        if let Some(mode) = self.permission_mode {
            mode
        } else if self.auto_approve_safe {
            AiPermissionMode::AutoSafe
        } else {
            AiPermissionMode::Manual
        }
    }

    pub fn is_full_auto(&self) -> bool {
        self.effective_permission_mode() == AiPermissionMode::FullAuto
    }

    pub fn set_permission_mode(&mut self, mode: AiPermissionMode) {
        self.permission_mode = Some(mode);
        self.auto_approve_safe = mode != AiPermissionMode::Manual;
    }

    /// Returns the active runtime AI configuration, resolving `active_profile` if configured.
    /// Never inherits top-level `[ai].api_key` into a named profile so cross-provider keys cannot
    /// leak and protocol-specific environment variables (`ANTHROPIC_API_KEY`, `GEMINI_API_KEY`)
    /// are honored cleanly when a profile leaves `api_key = ""`.
    pub fn effective_config(&self) -> AiConfig {
        self.resolve_named_profile(self.active_profile.as_deref())
            .unwrap_or_else(|| self.clone())
    }

    /// Resolves the runtime AI config for a specific model role (`Fast` / `Plan` / `Execute`),
    /// falling back gracefully to `effective_config()` when no dedicated profile is bound.
    pub fn effective_config_for_role(&self, role: AiModelRole) -> AiConfig {
        let preferred = match role {
            AiModelRole::Fast => self.fast_profile.as_deref(),
            AiModelRole::Plan => self.plan_profile.as_deref(),
            AiModelRole::Execute => self.execute_profile.as_deref(),
        };
        self.resolve_named_profile(preferred)
            .unwrap_or_else(|| self.effective_config())
    }

    fn resolve_named_profile(&self, profile_name: Option<&str>) -> Option<AiConfig> {
        let name = profile_name?.trim();
        if name.is_empty() {
            return None;
        }
        let prof = self
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))?;
        let mut eff = self.clone();
        eff.protocol = prof.protocol;
        eff.base_url = prof.base_url.clone();
        eff.model = prof.model.clone();
        eff.api_key = prof.api_key.clone();
        Some(eff)
    }

    pub fn effective_max_execute_steps(&self) -> usize {
        self.max_execute_steps
            .unwrap_or(crate::ai::MAX_EXECUTE_AGENT_STEPS)
            .clamp(2, 48)
    }

    /// Collects all non-empty configured API keys across top-level `[ai]` and `[[ai.profiles]]`
    /// plus the currently resolved key, for exact-match redaction when persisting transcripts.
    pub fn all_known_api_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        let mut push_if = |k: &str| {
            let trimmed = k.trim();
            if trimmed.len() >= 6 && !keys.iter().any(|x| x == trimmed) {
                keys.push(trimmed.to_string());
            }
        };
        push_if(&self.api_key);
        for p in &self.profiles {
            push_if(&p.api_key);
        }
        if let Some(resolved) = self.resolve_api_key() {
            push_if(&resolved);
        }
        keys
    }

    /// Switches `active_profile` to a named profile in `self.profiles` (or `None` for default `[ai]`).
    pub fn switch_profile(&mut self, name: Option<&str>) -> bool {
        match name {
            None => {
                self.active_profile = None;
                true
            }
            Some(target) => {
                if let Some(prof) = self
                    .profiles
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(target.trim()))
                    .cloned()
                {
                    self.active_profile = Some(prof.name);
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn active_display_label(&self) -> String {
        if let Some(active) = self.active_profile.as_deref()
            && self
                .profiles
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(active.trim()))
        {
            return active.to_string();
        }
        self.model.clone()
    }

    /// Resolves the API key from `config.toml` (including active profile) or standard env vars.
    pub fn resolve_api_key(&self) -> Option<String> {
        let eff = self.effective_config();
        let direct = eff.api_key.trim();
        if !direct.is_empty() {
            return Some(direct.to_string());
        }
        let env_candidates: &[&str] = match eff.protocol {
            AiProtocol::AnthropicMessages => &[
                "ANTHROPIC_API_KEY",
                "WMUX_AI_API_KEY",
            ],
            AiProtocol::Gemini => &[
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
                "WMUX_AI_API_KEY",
            ],
            AiProtocol::OpenAiCompatible => &[
                "WMUX_AI_API_KEY",
                "DASHSCOPE_API_KEY",
                "DEEPSEEK_API_KEY",
                "OPENAI_API_KEY",
            ],
        };
        for env_name in env_candidates {
            if let Ok(val) = std::env::var(env_name) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        None
    }

    pub fn is_local_endpoint(&self) -> bool {
        let eff = self.effective_config();
        let lower = eff.base_url.trim().to_ascii_lowercase();
        lower.starts_with("http://localhost")
            || lower.starts_with("http://127.0.0.1")
            || lower.starts_with("http://[::1]")
    }

    pub fn is_ready(&self) -> bool {
        let eff = self.effective_config();
        !eff.base_url.trim().is_empty()
            && !eff.model.trim().is_empty()
            && (self.resolve_api_key().is_some() || self.is_local_endpoint())
    }

    pub fn masked_api_key(&self) -> String {
        let Some(key) = self.resolve_api_key() else {
            return "未配置".to_string();
        };
        let chars: Vec<char> = key.chars().collect();
        if chars.len() <= 8 {
            "••••••••".to_string()
        } else {
            let head: String = chars[..3].iter().collect();
            let tail: String = chars[chars.len() - 4..].iter().collect();
            format!("{head}••••••{tail}")
        }
    }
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
    #[serde(default = "default_theme_name")]
    pub theme: String,
    /// Show the quick-start and shortcut guide modal when opening the GUI window.
    pub show_guide_on_startup: bool,
    /// Keep `wmuxd` and background shells running after closing the GUI window (`false` by default:
    /// closing the window saves the workspace snapshot and terminates `wmuxd` + all child shells).
    pub keep_daemon_on_close: bool,
    /// Optionally check GitHub Releases once on startup for newer stable versions (`true` by default).
    #[serde(default = "default_check_for_updates")]
    pub check_for_updates: bool,
    pub default_shell: Option<String>,
    /// Optional default working directory for new workspaces (defaults to user home directory).
    pub default_cwd: Option<String>,
    /// Optional tmux prefix chord, e.g. `"ctrl-b"` or `"ctrl-a"`. Disabled (`None`) by default.
    pub tmux_prefix: Option<String>,
    pub keybindings: HashMap<String, String>,
    pub profiles: Vec<ShellProfile>,
    pub ai: AiConfig,
    #[serde(default)]
    pub blocks: BlocksConfig,
}

pub const DEFAULT_BLOCKS_AUTO_COLLAPSE_LINES: usize = 200;
pub const MIN_BLOCKS_AUTO_COLLAPSE_LINES: usize = 32;
pub const MAX_BLOCKS_AUTO_COLLAPSE_LINES: usize = 50_000;

pub const DEFAULT_MAX_BLOCKS_PER_PANE: usize = 200;
pub const MIN_MAX_BLOCKS_PER_PANE: usize = 1;
pub const MAX_MAX_BLOCKS_PER_PANE: usize = 5_000;

pub const DEFAULT_MAX_LINES_PER_PANE: usize = 10_000;
pub const MIN_MAX_LINES_PER_PANE: usize = 100;
pub const MAX_MAX_LINES_PER_PANE: usize = 500_000;

pub const DEFAULT_PROCESS_PROBE_DELAY_MS: u64 = 2_000;
pub const MIN_PROCESS_PROBE_DELAY_MS: u64 = 250;
pub const MAX_PROCESS_PROBE_DELAY_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlocksConfig {
    pub enabled_by_default: bool,
    pub auto_collapse_lines: usize,
    pub max_blocks_per_pane: usize,
    pub max_lines_per_pane: usize,
    pub process_probe_delay_ms: u64,
}

impl Default for BlocksConfig {
    fn default() -> Self {
        Self {
            enabled_by_default: true,
            auto_collapse_lines: DEFAULT_BLOCKS_AUTO_COLLAPSE_LINES,
            max_blocks_per_pane: DEFAULT_MAX_BLOCKS_PER_PANE,
            max_lines_per_pane: DEFAULT_MAX_LINES_PER_PANE,
            process_probe_delay_ms: DEFAULT_PROCESS_PROBE_DELAY_MS,
        }
    }
}

impl BlocksConfig {
    /// Clamps numeric settings into safe runtime bounds so malformed or extreme
    /// user values cannot disable retention or cause unbounded memory usage.
    pub fn clamp_bounds(&mut self) {
        self.auto_collapse_lines = self.auto_collapse_lines.clamp(
            MIN_BLOCKS_AUTO_COLLAPSE_LINES,
            MAX_BLOCKS_AUTO_COLLAPSE_LINES,
        );
        self.max_blocks_per_pane = self
            .max_blocks_per_pane
            .clamp(MIN_MAX_BLOCKS_PER_PANE, MAX_MAX_BLOCKS_PER_PANE);
        self.max_lines_per_pane = self
            .max_lines_per_pane
            .clamp(MIN_MAX_LINES_PER_PANE, MAX_MAX_LINES_PER_PANE);
        self.process_probe_delay_ms = self
            .process_probe_delay_ms
            .clamp(MIN_PROCESS_PROBE_DELAY_MS, MAX_PROCESS_PROBE_DELAY_MS);
    }

    pub fn clamped(&self) -> Self {
        let mut copy = self.clone();
        copy.clamp_bounds();
        copy
    }
}

fn default_theme_name() -> String {
    "default_dark".to_string()
}

fn default_check_for_updates() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            font_family: "Cascadia Mono".to_string(),
            font_size: 14.0,
            line_height: 1.35,
            theme: default_theme_name(),
            show_guide_on_startup: true,
            keep_daemon_on_close: false,
            check_for_updates: true,
            default_shell: None,
            default_cwd: None,
            tmux_prefix: None,
            keybindings: HashMap::new(),
            profiles: Vec::new(),
            ai: AiConfig::default(),
            blocks: BlocksConfig::default(),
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
        let mut cfg: Self = toml::from_str(src)?;
        cfg.blocks.clamp_bounds();
        Ok(cfg)
    }

    pub fn load_or_create_default() -> Self {
        let path = Self::config_path();
        if path.exists() {
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(cfg) = Self::from_toml(&raw)
            {
                return cfg;
            }
            // Never overwrite an existing user config.toml on transient read/parse failure.
            return Self::default();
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
        Self::set_root_key_at(
            path,
            "show_guide_on_startup",
            &format!("show_guide_on_startup = {enabled}"),
        )
    }

    pub fn save_theme(theme_name: &str) -> Result<()> {
        Self::save_theme_at(&Self::config_path(), theme_name)
    }

    /// Updates `theme` in a TOML config file while preserving comments and other keys.
    pub fn save_theme_at(path: &Path, theme_name: &str) -> Result<()> {
        let escaped = theme_name.trim().replace('\\', "\\\\").replace('"', "\\\"");
        Self::set_root_key_at(path, "theme", &format!("theme = \"{escaped}\""))
    }

    fn set_root_key_at(path: &Path, key: &str, assignment: &str) -> Result<()> {
        let existing = std::fs::read_to_string(path)
            .unwrap_or_else(|_| DEFAULT_CONFIG_TEMPLATE.to_string());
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
            if let Some(rest) = uncommented.strip_prefix(key)
                && rest.trim_start().starts_with('=')
            {
                *line = assignment.to_string();
                updated = true;
                break;
            }
        }

        if !updated {
            match first_table_idx {
                Some(idx) => lines.insert(idx, assignment.to_string()),
                None => lines.push(assignment.to_string()),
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

    pub fn save_ai_config(ai: &AiConfig) -> Result<()> {
        Self::save_ai_config_at(&Self::config_path(), ai)
    }

    /// Updates or appends `[ai]`, `[[ai.profiles]]`, and `[[ai.mcp_servers]]` in `config.toml`
    /// while keeping all other root keys and tables intact.
    pub fn save_ai_config_at(path: &Path, ai: &AiConfig) -> Result<()> {
        let existing = std::fs::read_to_string(path)
            .unwrap_or_else(|_| DEFAULT_CONFIG_TEMPLATE.to_string());
        let mut kept_lines: Vec<String> = Vec::new();
        let mut in_ai_section = false;

        for line in existing.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                let header = trimmed
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                in_ai_section = header == "[ai]"
                    || header == "[[ai.profiles]]"
                    || header == "[[ai.mcp_servers]]"
                    || header.starts_with("[ai.");
                if in_ai_section {
                    continue;
                }
            }
            if !in_ai_section {
                kept_lines.push(line.to_string());
            }
        }

        while kept_lines.last().is_some_and(|l| l.trim().is_empty()) {
            kept_lines.pop();
        }

        let toml_str = |s: &str| toml::Value::String(s.to_string()).to_string();
        kept_lines.push(String::new());
        kept_lines.push("[ai]".to_string());
        kept_lines.push(format!("enabled = {}", ai.enabled));
        kept_lines.push(format!("protocol = {}", toml_str(ai.protocol.as_toml_str())));
        kept_lines.push(format!("base_url = {}", toml_str(ai.base_url.trim())));
        kept_lines.push(format!("model = {}", toml_str(ai.model.trim())));
        kept_lines.push(format!("api_key = {}", toml_str(ai.api_key.trim())));
        kept_lines.push(format!(
            "agent_mode = {}",
            toml_str(ai.agent_mode.as_toml_str())
        ));
        kept_lines.push(format!("auto_approve_safe = {}", ai.auto_approve_safe));
        if let Some(mode) = ai.permission_mode {
            kept_lines.push(format!("permission_mode = {}", toml_str(mode.as_toml_str())));
        }
        kept_lines.push(format!(
            "sidebar_width = {}",
            ai.sidebar_width.clamp(280, 640)
        ));
        if let Some(active) = ai.active_profile.as_deref().filter(|s| !s.trim().is_empty()) {
            kept_lines.push(format!("active_profile = {}", toml_str(active.trim())));
        }
        if let Some(fast) = ai.fast_profile.as_deref().filter(|s| !s.trim().is_empty()) {
            kept_lines.push(format!("fast_profile = {}", toml_str(fast.trim())));
        }
        if let Some(plan) = ai.plan_profile.as_deref().filter(|s| !s.trim().is_empty()) {
            kept_lines.push(format!("plan_profile = {}", toml_str(plan.trim())));
        }
        if let Some(exec) = ai.execute_profile.as_deref().filter(|s| !s.trim().is_empty()) {
            kept_lines.push(format!("execute_profile = {}", toml_str(exec.trim())));
        }
        if let Some(steps) = ai.max_execute_steps {
            kept_lines.push(format!("max_execute_steps = {}", steps.clamp(2, 48)));
        }
        if !ai.ghost_suggestions {
            kept_lines.push("ghost_suggestions = false".to_string());
        }

        for prof in &ai.profiles {
            kept_lines.push(String::new());
            kept_lines.push("[[ai.profiles]]".to_string());
            kept_lines.push(format!("name = {}", toml_str(prof.name.trim())));
            kept_lines.push(format!("protocol = {}", toml_str(prof.protocol.as_toml_str())));
            kept_lines.push(format!("base_url = {}", toml_str(prof.base_url.trim())));
            kept_lines.push(format!("model = {}", toml_str(prof.model.trim())));
            if !prof.api_key.trim().is_empty() {
                kept_lines.push(format!("api_key = {}", toml_str(prof.api_key.trim())));
            }
        }

        for srv in &ai.mcp_servers {
            kept_lines.push(String::new());
            kept_lines.push("[[ai.mcp_servers]]".to_string());
            kept_lines.push(format!("name = {}", toml_str(srv.name.trim())));
            kept_lines.push(format!("command = {}", toml_str(srv.command.trim())));
            if !srv.args.is_empty() {
                let args_str: Vec<String> = srv.args.iter().map(|a| toml_str(a)).collect();
                kept_lines.push(format!("args = [{}]", args_str.join(", ")));
            }
            kept_lines.push(format!("enabled = {}", srv.enabled));
            if !srv.env.is_empty() {
                let mut pairs: Vec<(&String, &String)> = srv.env.iter().collect();
                pairs.sort_by(|a, b| a.0.cmp(b.0));
                let env_parts: Vec<String> = pairs
                    .into_iter()
                    .map(|(k, v)| format!("{} = {}", toml_str(k), toml_str(v)))
                    .collect();
                kept_lines.push(format!("env = {{ {} }}", env_parts.join(", ")));
            }
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = kept_lines.join("\n");
        out.push('\n');
        let unique = format!(
            "tmp.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let tmp_path = path.with_extension(unique);
        std::fs::write(&tmp_path, &out)?;
        if std::fs::rename(&tmp_path, path).is_err() {
            std::fs::write(path, &out)?;
            let _ = std::fs::remove_file(&tmp_path);
        }
        Ok(())
    }
}

const DEFAULT_CONFIG_TEMPLATE: &str = r#"# wmux configuration
font_family = "Cascadia Mono"
font_size = 14.0
line_height = 1.35
# Built-in themes: "default_dark", "catppuccin_mocha", "tokyo_night", "one_dark", "github_light"
theme = "default_dark"

# Show quick-start & shortcut guide when opening the window:
show_guide_on_startup = true

# Close all background processes (wmuxd + child shells) when closing the window:
keep_daemon_on_close = false

# Non-intrusive GitHub Releases update check on startup:
check_for_updates = true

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
# toggle_ai_agent = "ctrl+shift+i"
# toggle_block_mode = "ctrl+shift+k"
# select_prev_block = "ctrl+up"
# select_next_block = "ctrl+down"
# copy = "ctrl+shift+c"
# paste = "ctrl+shift+v"

[blocks]
enabled_by_default = true
auto_collapse_lines = 200
max_blocks_per_pane = 200
max_lines_per_pane = 10000
process_probe_delay_ms = 2000

[ai]
enabled = true
# Protocol: "openai_compatible", "anthropic_messages", or "gemini"
protocol = "openai_compatible"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
model = "qwen-plus"
# Supports env WMUX_AI_API_KEY / ANTHROPIC_API_KEY / GEMINI_API_KEY / DASHSCOPE_API_KEY / DEEPSEEK_API_KEY / OPENAI_API_KEY:
api_key = ""
# Permission mode: "manual" (ask every tool), "auto_safe" (auto read-only), or "full_auto" (auto all tools)
# permission_mode = "auto_safe"
auto_approve_safe = true
sidebar_width = 380

# Optional multi-model profiles (switchable in AI sidebar header or Ctrl+Shift+P):
# [[ai.profiles]]
# name = "Claude Sonnet"
# protocol = "anthropic_messages"
# base_url = "https://api.anthropic.com"
# model = "claude-sonnet-4-20250514"
# api_key = ""

# Optional local Stdio MCP servers (JSON-RPC 2.0):
# [[ai.mcp_servers]]
# name = "filesystem"
# command = "npx"
# args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
# enabled = true
"#;

pub struct KeymapRouter {
    direct: HashMap<KeyStroke, AppAction>,
    tmux_prefix: Option<KeyStroke>,
    prefix_armed: bool,
}

impl KeymapRouter {
    pub fn new(config: &AppConfig) -> Self {
        let mut direct = HashMap::new();
        let defaults: [(&str, &str, AppAction); 25] = [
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
            ("toggle_ai_agent", "ctrl+shift+i", AppAction::ToggleAiAgentMode),
            ("toggle_ai_assistant", "ctrl+shift+y", AppAction::ToggleAiAssistant),
            ("find_in_pane", "ctrl+shift+f", AppAction::FindInPane),
            ("command_palette", "ctrl+shift+p", AppAction::CommandPalette),
            ("toggle_broadcast", "ctrl+alt+b", AppAction::ToggleBroadcastInput),
            ("toggle_mission_control", "ctrl+shift+m", AppAction::ToggleMissionControl),
            ("toggle_block_mode", "ctrl+shift+k", AppAction::TogglePaneViewMode),
            ("select_prev_block", "ctrl+up", AppAction::SelectPrevBlock),
            ("select_next_block", "ctrl+down", AppAction::SelectNextBlock),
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
                "/" => KeyOutcome::Action(AppAction::FindInPane),
                ":" => KeyOutcome::Action(AppAction::CommandPalette),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_config_defaults_and_template_parse_cleanly() {
        let defaults = BlocksConfig::default();
        assert!(defaults.enabled_by_default);
        assert_eq!(defaults.auto_collapse_lines, 200);
        assert_eq!(defaults.max_blocks_per_pane, 200);
        assert_eq!(defaults.max_lines_per_pane, 10_000);
        assert_eq!(defaults.process_probe_delay_ms, 2_000);

        let from_template = AppConfig::from_toml(DEFAULT_CONFIG_TEMPLATE).unwrap();
        assert_eq!(from_template.blocks, defaults);
    }

    #[test]
    fn blocks_config_partial_toml_uses_defaults_for_missing_fields() {
        let cfg = AppConfig::from_toml(
            r#"
            [blocks]
            enabled_by_default = false
            max_lines_per_pane = 25000
            "#,
        )
        .unwrap();
        assert!(!cfg.blocks.enabled_by_default);
        assert_eq!(cfg.blocks.auto_collapse_lines, 200);
        assert_eq!(cfg.blocks.max_blocks_per_pane, 200);
        assert_eq!(cfg.blocks.max_lines_per_pane, 25_000);
        assert_eq!(cfg.blocks.process_probe_delay_ms, 2_000);
    }

    #[test]
    fn blocks_config_clamps_out_of_bounds_values() {
        let low = AppConfig::from_toml(
            r#"
            [blocks]
            auto_collapse_lines = 0
            max_blocks_per_pane = 0
            max_lines_per_pane = 5
            process_probe_delay_ms = 10
            "#,
        )
        .unwrap();
        assert_eq!(low.blocks.auto_collapse_lines, MIN_BLOCKS_AUTO_COLLAPSE_LINES);
        assert_eq!(low.blocks.max_blocks_per_pane, MIN_MAX_BLOCKS_PER_PANE);
        assert_eq!(low.blocks.max_lines_per_pane, MIN_MAX_LINES_PER_PANE);
        assert_eq!(low.blocks.process_probe_delay_ms, MIN_PROCESS_PROBE_DELAY_MS);

        let high = AppConfig::from_toml(
            r#"
            [blocks]
            auto_collapse_lines = 999999
            max_blocks_per_pane = 999999
            max_lines_per_pane = 99999999
            process_probe_delay_ms = 9999999
            "#,
        )
        .unwrap();
        assert_eq!(high.blocks.auto_collapse_lines, MAX_BLOCKS_AUTO_COLLAPSE_LINES);
        assert_eq!(high.blocks.max_blocks_per_pane, MAX_MAX_BLOCKS_PER_PANE);
        assert_eq!(high.blocks.max_lines_per_pane, MAX_MAX_LINES_PER_PANE);
        assert_eq!(high.blocks.process_probe_delay_ms, MAX_PROCESS_PROBE_DELAY_MS);
    }
}
