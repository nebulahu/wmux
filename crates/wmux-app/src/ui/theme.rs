use gpui::{BoxShadow, Hsla, Rgba, point, px, rgb, rgba};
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
    WarmCharcoal = 5,
    CatppuccinMocha = 1,
    TokyoNight = 2,
    OneDark = 3,
    GitHubLight = 4,
}

impl ThemeId {
    pub const ALL: [Self; 6] = [
        Self::DefaultDark,
        Self::WarmCharcoal,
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
            5 => Self::WarmCharcoal,
            _ => Self::DefaultDark,
        }
    }

    pub fn parse(raw: &str) -> Self {
        let norm = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match norm.as_str() {
            "warm_charcoal" | "charcoal" | "warm" => Self::WarmCharcoal,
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
            Self::WarmCharcoal => "warm_charcoal",
            Self::CatppuccinMocha => "catppuccin_mocha",
            Self::TokyoNight => "tokyo_night",
            Self::OneDark => "one_dark",
            Self::GitHubLight => "github_light",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DefaultDark => "Obsidian Dark (曜石深黑)",
            Self::WarmCharcoal => "Warm Charcoal (暖炭黑 · 琥珀金)",
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::TokyoNight => "Tokyo Night",
            Self::OneDark => "One Dark",
            Self::GitHubLight => "Studio Light (明亮浅色)",
        }
    }

    pub fn is_light(self) -> bool {
        matches!(self, Self::GitHubLight)
    }
}

#[derive(Clone, Copy)]
struct ThemePalette {
    bg_shell: u32,
    bg_canvas: u32,
    bg_sidebar: u32,
    bg_titlebar: u32,
    bg_surface_elevated: u32,
    bg_input: u32,
    bg_card: u32,
    bg_card_active: u32,
    bg_card_hover: u32,
    border_subtle_rgba: u32,
    border_strong_rgba: u32,
    border_focus: u32,
    text_primary: u32,
    text_secondary: u32,
    text_muted: u32,
    accent_blue: u32,
    accent_tint_rgba: u32,
    status_running: u32,
    status_waiting: u32,
    status_waiting_tint_rgba: u32,
    status_completed: u32,
    status_completed_tint_rgba: u32,
    status_error: u32,
    status_error_tint_rgba: u32,
    selection_bg_rgba: u32,
    search_match_rgba: u32,
    search_active_rgba: u32,
    broadcast_border: u32,
    overlay_backdrop_rgba: u32,
    bg_modal: u32,
    bg_kbd: u32,
    border_kbd_rgba: u32,
}

const fn palette_for(id: ThemeId) -> ThemePalette {
    match id {
        ThemeId::DefaultDark => ThemePalette {
            bg_shell: 0x06070a,
            bg_canvas: 0x0b0d12,
            bg_sidebar: 0x0e1118,
            bg_titlebar: 0x06070a,
            bg_surface_elevated: 0x191f2c,
            bg_input: 0x11151e,
            bg_card: 0x141822,
            bg_card_active: 0x222c42,
            bg_card_hover: 0x1e2536,
            border_subtle_rgba: 0xffffff14,
            border_strong_rgba: 0xffffff29,
            border_focus: 0x58a6ff,
            text_primary: 0xeef2f8,
            text_secondary: 0x9ba7bc,
            text_muted: 0x66738a,
            accent_blue: 0x58a6ff,
            accent_tint_rgba: 0x58a6ff24,
            status_running: 0x58a6ff,
            status_waiting: 0xe3b341,
            status_waiting_tint_rgba: 0xe3b34124,
            status_completed: 0x3fb950,
            status_completed_tint_rgba: 0x3fb95022,
            status_error: 0xf85149,
            status_error_tint_rgba: 0xf8514924,
            selection_bg_rgba: 0x388bfd55,
            search_match_rgba: 0xe3b34155,
            search_active_rgba: 0xff9e64aa,
            broadcast_border: 0xe3b341,
            overlay_backdrop_rgba: 0x04060bd8,
            bg_modal: 0x141822,
            bg_kbd: 0x1d2434,
            border_kbd_rgba: 0xffffff26,
        },
        ThemeId::WarmCharcoal => ThemePalette {
            bg_shell: 0x111110,
            bg_canvas: 0x161615,
            bg_sidebar: 0x1b1b19,
            bg_titlebar: 0x111110,
            bg_surface_elevated: 0x282825,
            bg_input: 0x1e1e1c,
            bg_card: 0x21211f,
            bg_card_active: 0x34332d,
            bg_card_hover: 0x2f2f2b,
            border_subtle_rgba: 0xfffaf017,
            border_strong_rgba: 0xfffaf02e,
            border_focus: 0xe09f56,
            text_primary: 0xf3f1ec,
            text_secondary: 0xb4afa4,
            text_muted: 0x7d786d,
            accent_blue: 0xe09f56,
            accent_tint_rgba: 0xe09f5628,
            status_running: 0xe09f56,
            status_waiting: 0xe6b450,
            status_waiting_tint_rgba: 0xe6b45026,
            status_completed: 0x6bc46d,
            status_completed_tint_rgba: 0x6bc46d24,
            status_error: 0xec6a5e,
            status_error_tint_rgba: 0xec6a5e26,
            selection_bg_rgba: 0xe09f5644,
            search_match_rgba: 0xe6b45055,
            search_active_rgba: 0xe09f56aa,
            broadcast_border: 0xe6b450,
            overlay_backdrop_rgba: 0x0a0a09d8,
            bg_modal: 0x21211f,
            bg_kbd: 0x2c2b27,
            border_kbd_rgba: 0xfffaf028,
        },
        ThemeId::CatppuccinMocha => ThemePalette {
            bg_shell: 0x11111b,
            bg_canvas: 0x1e1e2e,
            bg_sidebar: 0x181825,
            bg_titlebar: 0x11111b,
            bg_surface_elevated: 0x27293d,
            bg_input: 0x181825,
            bg_card: 0x24273a,
            bg_card_active: 0x313244,
            bg_card_hover: 0x2b2d3f,
            border_subtle_rgba: 0xcdd6f416,
            border_strong_rgba: 0xcdd6f42c,
            border_focus: 0x89b4fa,
            text_primary: 0xcdd6f4,
            text_secondary: 0xa6adc8,
            text_muted: 0x6c7086,
            accent_blue: 0x89b4fa,
            accent_tint_rgba: 0x89b4fa24,
            status_running: 0x89b4fa,
            status_waiting: 0xf9e2af,
            status_waiting_tint_rgba: 0xf9e2af22,
            status_completed: 0xa6e3a1,
            status_completed_tint_rgba: 0xa6e3a122,
            status_error: 0xf38ba8,
            status_error_tint_rgba: 0xf38ba822,
            selection_bg_rgba: 0x585b7088,
            search_match_rgba: 0xf9e2af55,
            search_active_rgba: 0xfab387aa,
            broadcast_border: 0xf9e2af,
            overlay_backdrop_rgba: 0x11111bd4,
            bg_modal: 0x1e1e2e,
            bg_kbd: 0x313244,
            border_kbd_rgba: 0xcdd6f428,
        },
        ThemeId::TokyoNight => ThemePalette {
            bg_shell: 0x101118,
            bg_canvas: 0x1a1b26,
            bg_sidebar: 0x16161e,
            bg_titlebar: 0x101118,
            bg_surface_elevated: 0x22263a,
            bg_input: 0x15161f,
            bg_card: 0x1f2335,
            bg_card_active: 0x292e42,
            bg_card_hover: 0x24283b,
            border_subtle_rgba: 0xc0caf516,
            border_strong_rgba: 0xc0caf52c,
            border_focus: 0x7dcfff,
            text_primary: 0xc0caf5,
            text_secondary: 0xa9b1d6,
            text_muted: 0x565f89,
            accent_blue: 0x7aa2f7,
            accent_tint_rgba: 0x7aa2f724,
            status_running: 0x7dcfff,
            status_waiting: 0xe0af68,
            status_waiting_tint_rgba: 0xe0af6822,
            status_completed: 0x9ece6a,
            status_completed_tint_rgba: 0x9ece6a22,
            status_error: 0xf7768e,
            status_error_tint_rgba: 0xf7768e22,
            selection_bg_rgba: 0x364a8288,
            search_match_rgba: 0xe0af6855,
            search_active_rgba: 0xff9e64aa,
            broadcast_border: 0xff9e64,
            overlay_backdrop_rgba: 0x0f0f14d4,
            bg_modal: 0x1a1b26,
            bg_kbd: 0x292e42,
            border_kbd_rgba: 0xc0caf528,
        },
        ThemeId::OneDark => ThemePalette {
            bg_shell: 0x181a1f,
            bg_canvas: 0x23272e,
            bg_sidebar: 0x1e2228,
            bg_titlebar: 0x181a1f,
            bg_surface_elevated: 0x2f3540,
            bg_input: 0x1e2228,
            bg_card: 0x282c34,
            bg_card_active: 0x353b45,
            bg_card_hover: 0x303640,
            border_subtle_rgba: 0xffffff14,
            border_strong_rgba: 0xffffff28,
            border_focus: 0x61afef,
            text_primary: 0xd7dae0,
            text_secondary: 0x9da5b4,
            text_muted: 0x636b78,
            accent_blue: 0x61afef,
            accent_tint_rgba: 0x61afef24,
            status_running: 0x61afef,
            status_waiting: 0xe5c07b,
            status_waiting_tint_rgba: 0xe5c07b22,
            status_completed: 0x98c379,
            status_completed_tint_rgba: 0x98c37922,
            status_error: 0xe06c75,
            status_error_tint_rgba: 0xe06c7522,
            selection_bg_rgba: 0x3e445199,
            search_match_rgba: 0xe5c07b55,
            search_active_rgba: 0xd19a66aa,
            broadcast_border: 0xe5c07b,
            overlay_backdrop_rgba: 0x181a1fd4,
            bg_modal: 0x23272e,
            bg_kbd: 0x353b45,
            border_kbd_rgba: 0xffffff24,
        },
        ThemeId::GitHubLight => ThemePalette {
            bg_shell: 0xe8ecf2,
            bg_canvas: 0xffffff,
            bg_sidebar: 0xf5f7fa,
            bg_titlebar: 0xe8ecf2,
            bg_surface_elevated: 0xffffff,
            bg_input: 0xf3f5f9,
            bg_card: 0xf8fafc,
            bg_card_active: 0xe4eefb,
            bg_card_hover: 0xedf1f7,
            border_subtle_rgba: 0x0f172a17,
            border_strong_rgba: 0x0f172a2e,
            border_focus: 0x0969da,
            text_primary: 0x111827,
            text_secondary: 0x4b5563,
            text_muted: 0x6b7280,
            accent_blue: 0x0969da,
            accent_tint_rgba: 0x0969da1c,
            status_running: 0x0969da,
            status_waiting: 0x9a6700,
            status_waiting_tint_rgba: 0x9a67001e,
            status_completed: 0x1a7f37,
            status_completed_tint_rgba: 0x1a7f371c,
            status_error: 0xcf222e,
            status_error_tint_rgba: 0xcf222e1c,
            selection_bg_rgba: 0x0969da33,
            search_match_rgba: 0xd4a72c55,
            search_active_rgba: 0xfb850099,
            broadcast_border: 0xbc4c00,
            overlay_backdrop_rgba: 0x0f172a55,
            bg_modal: 0xffffff,
            bg_kbd: 0xeaeef2,
            border_kbd_rgba: 0x0f172a24,
        },
    }
}

static ACTIVE_THEME_ID: AtomicU8 = AtomicU8::new(0);

pub struct Theme;

impl Theme {
    /// Unified Windows CJK-friendly UI sans-serif font family across all chrome, cards, and modals.
    pub const UI_FONT_FAMILY: &'static str = "Microsoft YaHei UI";

    pub fn active() -> ThemeId {
        ThemeId::from_u8(ACTIVE_THEME_ID.load(Ordering::Relaxed))
    }

    pub fn set_active(id: ThemeId) {
        ACTIVE_THEME_ID.store(id as u8, Ordering::Relaxed);
    }

    fn p() -> ThemePalette {
        palette_for(Self::active())
    }

    /// Outer Arc-style workstation frame shell behind the floating rounded canvas and drawers.
    pub fn bg_shell() -> Hsla {
        rgb(Self::p().bg_shell).into()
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

    /// Elevated workstation surface (WarpInput composer, inline AI turns, floating banners).
    pub fn bg_surface_elevated() -> Hsla {
        rgb(Self::p().bg_surface_elevated).into()
    }

    /// Recessed input field surface for text inputs and search boxes.
    pub fn bg_input() -> Hsla {
        rgb(Self::p().bg_input).into()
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
        rgba(Self::p().border_subtle_rgba).into()
    }

    /// Higher-contrast translucent hairline for modals, elevated cards, and hovered interactive controls.
    pub fn border_strong() -> Hsla {
        rgba(Self::p().border_strong_rgba).into()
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

    /// Soft translucent accent wash for active pills, tabs, and highlighted badges.
    pub fn accent_tint() -> Hsla {
        rgba(Self::p().accent_tint_rgba).into()
    }

    pub fn status_running() -> Hsla {
        rgb(Self::p().status_running).into()
    }

    pub fn status_waiting() -> Hsla {
        rgb(Self::p().status_waiting).into()
    }

    pub fn status_waiting_tint() -> Hsla {
        rgba(Self::p().status_waiting_tint_rgba).into()
    }

    pub fn status_completed() -> Hsla {
        rgb(Self::p().status_completed).into()
    }

    pub fn status_completed_tint() -> Hsla {
        rgba(Self::p().status_completed_tint_rgba).into()
    }

    pub fn status_error() -> Hsla {
        rgb(Self::p().status_error).into()
    }

    pub fn status_error_tint() -> Hsla {
        rgba(Self::p().status_error_tint_rgba).into()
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
        rgba(Self::p().border_kbd_rgba).into()
    }

    /// Soft elevation shadow for the main Arc floating canvas and side AI drawer.
    pub fn shadow_card() -> Vec<BoxShadow> {
        let color = if Self::active().is_light() {
            rgba(0x0f172a18).into()
        } else {
            rgba(0x0000005c).into()
        };
        vec![BoxShadow {
            color,
            offset: point(px(0.0), px(4.0)),
            blur_radius: px(18.0),
            spread_radius: px(0.0),
        }]
    }

    /// Crisp elevated shadow for the floating WarpInput command island and banners.
    pub fn shadow_floating() -> Vec<BoxShadow> {
        let (c1, c2) = if Self::active().is_light() {
            (rgba(0x0f172a1a).into(), rgba(0x0f172a0d).into())
        } else {
            (rgba(0x00000070).into(), rgba(0x00000038).into())
        };
        vec![
            BoxShadow {
                color: c1,
                offset: point(px(0.0), px(8.0)),
                blur_radius: px(24.0),
                spread_radius: px(-2.0),
            },
            BoxShadow {
                color: c2,
                offset: point(px(0.0), px(2.0)),
                blur_radius: px(6.0),
                spread_radius: px(0.0),
            },
        ]
    }

    /// Deep ambient shadow for centered modal dialogs and command palette.
    pub fn shadow_modal() -> Vec<BoxShadow> {
        let color = if Self::active().is_light() {
            rgba(0x0f172a2e).into()
        } else {
            rgba(0x00000099).into()
        };
        vec![BoxShadow {
            color,
            offset: point(px(0.0), px(18.0)),
            blur_radius: px(48.0),
            spread_radius: px(-4.0),
        }]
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
