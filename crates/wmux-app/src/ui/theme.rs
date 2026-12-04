use gpui::{Hsla, Rgba, rgb, rgba};
use std::sync::atomic::{AtomicU8, Ordering};
use wmux_protocol::model::{AgentStatus, Rgb};

const DAEMON_DEFAULT_FG: Rgb = Rgb::new(226, 232, 240);
const DAEMON_WHITE: Rgb = Rgb::new(192, 202, 245);
const DAEMON_BRIGHT_WHITE: Rgb = Rgb::new(248, 250, 252);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum ThemeId {
    #[default]
    DefaultDark = 0,
    CatppuccinMocha = 1,
    TokyoNight = 2,
    OneDark = 3,
    GitHubLight = 4,
}

impl ThemeId {
    pub const ALL: [Self; 5] = [
        Self::DefaultDark,
        Self::CatppuccinMocha,
        Self::TokyoNight,
        Self::OneDark,
        Self::GitHubLight,
    ];

    pub fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::CatppuccinMocha,
            2 => Self::TokyoNight,
            3 => Self::OneDark,
            4 => Self::GitHubLight,
            _ => Self::DefaultDark,
        }
    }

    pub fn parse(raw: &str) -> Self {
        let norm = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match norm.as_str() {
            "catppuccin" | "catppuccin_mocha" | "mocha" => Self::CatppuccinMocha,
            "tokyo_night" | "tokyonight" => Self::TokyoNight,
            "one_dark" | "onedark" => Self::OneDark,
            "github_light" | "light" => Self::GitHubLight,
            _ => Self::DefaultDark,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DefaultDark => "default_dark",
            Self::CatppuccinMocha => "catppuccin_mocha",
            Self::TokyoNight => "tokyo_night",
            Self::OneDark => "one_dark",
            Self::GitHubLight => "github_light",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DefaultDark => "Default Dark (默认深色)",
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::TokyoNight => "Tokyo Night",
            Self::OneDark => "One Dark",
            Self::GitHubLight => "GitHub Light (明亮浅色)",
        }
    }

    pub fn is_light(self) -> bool {
        matches!(self, Self::GitHubLight)
    }
}

#[derive(Clone, Copy)]
struct ThemePalette {
    bg_canvas: u32,
    bg_sidebar: u32,
    bg_titlebar: u32,
    bg_card: u32,
    bg_card_active: u32,
    bg_card_hover: u32,
    border_subtle: u32,
    border_focus: u32,
    text_primary: u32,
    text_secondary: u32,
    text_muted: u32,
    accent_blue: u32,
    status_running: u32,
    status_waiting: u32,
    status_completed: u32,
    status_error: u32,
    selection_bg_rgba: u32,
    search_match_rgba: u32,
    search_active_rgba: u32,
    broadcast_border: u32,
    overlay_backdrop_rgba: u32,
    bg_modal: u32,
    bg_kbd: u32,
    border_kbd: u32,
}

const fn palette_for(id: ThemeId) -> ThemePalette {
    match id {
        ThemeId::DefaultDark => ThemePalette {
            bg_canvas: 0x0f1219,
            bg_sidebar: 0x131722,
            bg_titlebar: 0x151a26,
            bg_card: 0x1a2030,
            bg_card_active: 0x21293d,
            bg_card_hover: 0x1e2536,
            border_subtle: 0x252d40,
            border_focus: 0x7aa2f7,
            text_primary: 0xe2e8f0,
            text_secondary: 0x94a3b8,
            text_muted: 0x64748b,
            accent_blue: 0x7aa2f7,
            status_running: 0x7aa2f7,
            status_waiting: 0xe0af68,
            status_completed: 0x9ece6a,
            status_error: 0xf7768e,
            selection_bg_rgba: 0x3b599888,
            search_match_rgba: 0xe0af6855,
            search_active_rgba: 0xff9e64aa,
            broadcast_border: 0xe0af68,
            overlay_backdrop_rgba: 0x070a10cc,
            bg_modal: 0x141925,
            bg_kbd: 0x232c42,
            border_kbd: 0x364362,
        },
        ThemeId::CatppuccinMocha => ThemePalette {
            bg_canvas: 0x1e1e2e,
            bg_sidebar: 0x181825,
            bg_titlebar: 0x11111b,
            bg_card: 0x24273a,
            bg_card_active: 0x313244,
            bg_card_hover: 0x2b2d3f,
            border_subtle: 0x313244,
            border_focus: 0x89b4fa,
            text_primary: 0xcdd6f4,
            text_secondary: 0xa6adc8,
            text_muted: 0x6c7086,
            accent_blue: 0x89b4fa,
            status_running: 0x89b4fa,
            status_waiting: 0xf9e2af,
            status_completed: 0xa6e3a1,
            status_error: 0xf38ba8,
            selection_bg_rgba: 0x585b7088,
            search_match_rgba: 0xf9e2af55,
            search_active_rgba: 0xfab387aa,
            broadcast_border: 0xf9e2af,
            overlay_backdrop_rgba: 0x11111bcc,
            bg_modal: 0x181825,
            bg_kbd: 0x313244,
            border_kbd: 0x45475a,
        },
        ThemeId::TokyoNight => ThemePalette {
            bg_canvas: 0x1a1b26,
            bg_sidebar: 0x16161e,
            bg_titlebar: 0x13141c,
            bg_card: 0x1f2335,
            bg_card_active: 0x292e42,
            bg_card_hover: 0x24283b,
            border_subtle: 0x292e42,
            border_focus: 0x7dcfff,
            text_primary: 0xc0caf5,
            text_secondary: 0xa9b1d6,
            text_muted: 0x565f89,
            accent_blue: 0x7aa2f7,
            status_running: 0x7dcfff,
            status_waiting: 0xe0af68,
            status_completed: 0x9ece6a,
            status_error: 0xf7768e,
            selection_bg_rgba: 0x364a8288,
            search_match_rgba: 0xe0af6855,
            search_active_rgba: 0xff9e64aa,
            broadcast_border: 0xff9e64,
            overlay_backdrop_rgba: 0x0f0f14cc,
            bg_modal: 0x16161e,
            bg_kbd: 0x292e42,
            border_kbd: 0x3b4261,
        },
        ThemeId::OneDark => ThemePalette {
            bg_canvas: 0x282c34,
            bg_sidebar: 0x21252b,
            bg_titlebar: 0x1d2026,
            bg_card: 0x2c313a,
            bg_card_active: 0x353b45,
            bg_card_hover: 0x303640,
            border_subtle: 0x353b45,
            border_focus: 0x61afef,
            text_primary: 0xabb2bf,
            text_secondary: 0x9da5b4,
            text_muted: 0x5c6370,
            accent_blue: 0x61afef,
            status_running: 0x61afef,
            status_waiting: 0xe5c07b,
            status_completed: 0x98c379,
            status_error: 0xe06c75,
            selection_bg_rgba: 0x3e445199,
            search_match_rgba: 0xe5c07b55,
            search_active_rgba: 0xd19a66aa,
            broadcast_border: 0xe5c07b,
            overlay_backdrop_rgba: 0x181a1fcc,
            bg_modal: 0x21252b,
            bg_kbd: 0x353b45,
            border_kbd: 0x4b5263,
        },
        ThemeId::GitHubLight => ThemePalette {
            bg_canvas: 0xffffff,
            bg_sidebar: 0xf6f8fa,
            bg_titlebar: 0xeaeef2,
            bg_card: 0xffffff,
            bg_card_active: 0xddf4ff,
            bg_card_hover: 0xf3f4f6,
            border_subtle: 0xd0d7de,
            border_focus: 0x0969da,
            text_primary: 0x1f2328,
            text_secondary: 0x57606a,
            text_muted: 0x6e7781,
            accent_blue: 0x0969da,
            status_running: 0x0969da,
            status_waiting: 0x9a6700,
            status_completed: 0x1a7f37,
            status_error: 0xcf222e,
            selection_bg_rgba: 0x0969da33,
            search_match_rgba: 0xd4a72c55,
            search_active_rgba: 0xfb850099,
            broadcast_border: 0xbc4c00,
            overlay_backdrop_rgba: 0x1f232866,
            bg_modal: 0xffffff,
            bg_kbd: 0xeaeef2,
            border_kbd: 0xd0d7de,
        },
    }
}

static ACTIVE_THEME_ID: AtomicU8 = AtomicU8::new(0);

pub struct Theme;

impl Theme {
    pub fn active() -> ThemeId {
        ThemeId::from_u8(ACTIVE_THEME_ID.load(Ordering::Relaxed))
    }

    pub fn set_active(id: ThemeId) {
        ACTIVE_THEME_ID.store(id as u8, Ordering::Relaxed);
    }

    fn p() -> ThemePalette {
        palette_for(Self::active())
    }

    pub fn bg_canvas() -> Hsla {
        rgb(Self::p().bg_canvas).into()
    }

    pub fn bg_sidebar() -> Hsla {
        rgb(Self::p().bg_sidebar).into()
    }

    pub fn bg_titlebar() -> Hsla {
        rgb(Self::p().bg_titlebar).into()
    }

    pub fn bg_card() -> Hsla {
        rgb(Self::p().bg_card).into()
    }

    pub fn bg_card_active() -> Hsla {
        rgb(Self::p().bg_card_active).into()
    }

    pub fn bg_card_hover() -> Hsla {
        rgb(Self::p().bg_card_hover).into()
    }

    pub fn border_subtle() -> Hsla {
        rgb(Self::p().border_subtle).into()
    }

    pub fn border_focus() -> Hsla {
        rgb(Self::p().border_focus).into()
    }

    pub fn text_primary() -> Hsla {
        rgb(Self::p().text_primary).into()
    }

    pub fn text_secondary() -> Hsla {
        rgb(Self::p().text_secondary).into()
    }

    pub fn text_muted() -> Hsla {
        rgb(Self::p().text_muted).into()
    }

    pub fn accent_blue() -> Hsla {
        rgb(Self::p().accent_blue).into()
    }

    pub fn status_running() -> Hsla {
        rgb(Self::p().status_running).into()
    }

    pub fn status_waiting() -> Hsla {
        rgb(Self::p().status_waiting).into()
    }

    pub fn status_completed() -> Hsla {
        rgb(Self::p().status_completed).into()
    }

    pub fn status_error() -> Hsla {
        rgb(Self::p().status_error).into()
    }

    pub fn selection_bg() -> Hsla {
        rgba(Self::p().selection_bg_rgba).into()
    }

    pub fn search_match_bg() -> Hsla {
        rgba(Self::p().search_match_rgba).into()
    }

    pub fn search_active_bg() -> Hsla {
        rgba(Self::p().search_active_rgba).into()
    }

    pub fn broadcast_border() -> Hsla {
        rgb(Self::p().broadcast_border).into()
    }

    pub fn overlay_backdrop() -> Hsla {
        rgba(Self::p().overlay_backdrop_rgba).into()
    }

    pub fn bg_modal() -> Hsla {
        rgb(Self::p().bg_modal).into()
    }

    pub fn bg_kbd() -> Hsla {
        rgb(Self::p().bg_kbd).into()
    }

    pub fn border_kbd() -> Hsla {
        rgb(Self::p().border_kbd).into()
    }

    pub fn status_color(status: AgentStatus) -> Hsla {
        match status {
            AgentStatus::Idle => Self::text_muted(),
            AgentStatus::Running => Self::status_running(),
            AgentStatus::WaitingInput => Self::status_waiting(),
            AgentStatus::Completed => Self::status_completed(),
            AgentStatus::Error => Self::status_error(),
        }
    }

    pub fn status_label(status: AgentStatus) -> Option<&'static str> {
        match status {
            AgentStatus::Idle => None,
            AgentStatus::Running => Some("Running"),
            AgentStatus::WaitingInput => Some("Waiting"),
            AgentStatus::Completed => Some("Done"),
            AgentStatus::Error => Some("Error"),
        }
    }

    /// Maps daemon terminal cell foreground colors onto the active theme so default text
    /// and ANSI white remain crisp across both dark themes and `GitHub Light`.
    pub fn terminal_fg(c: Rgb) -> Hsla {
        let active = Self::active();
        if c == DAEMON_DEFAULT_FG {
            return Self::text_primary();
        }
        if active.is_light() && (c == DAEMON_WHITE || c == DAEMON_BRIGHT_WHITE) {
            return Self::text_primary();
        }
        Self::from_rgb(c)
    }

    pub fn from_rgb(c: Rgb) -> Hsla {
        Rgba {
            r: c.r as f32 / 255.0,
            g: c.g as f32 / 255.0,
            b: c.b as f32 / 255.0,
            a: 1.0,
        }
        .into()
    }
}
