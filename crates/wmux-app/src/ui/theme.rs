use gpui::{Hsla, Rgba, rgb, rgba};
use wmux_protocol::model::{AgentStatus, Rgb};

pub struct Theme;

impl Theme {
    pub fn bg_canvas() -> Hsla {
        rgb(0x0f1219).into()
    }

    pub fn bg_sidebar() -> Hsla {
        rgb(0x131722).into()
    }

    pub fn bg_titlebar() -> Hsla {
        rgb(0x151a26).into()
    }

    pub fn bg_card() -> Hsla {
        rgb(0x1a2030).into()
    }

    pub fn bg_card_active() -> Hsla {
        rgb(0x21293d).into()
    }

    pub fn bg_card_hover() -> Hsla {
        rgb(0x1e2536).into()
    }

    pub fn border_subtle() -> Hsla {
        rgb(0x252d40).into()
    }

    pub fn border_focus() -> Hsla {
        rgb(0x7aa2f7).into()
    }

    pub fn text_primary() -> Hsla {
        rgb(0xe2e8f0).into()
    }

    pub fn text_secondary() -> Hsla {
        rgb(0x94a3b8).into()
    }

    pub fn text_muted() -> Hsla {
        rgb(0x64748b).into()
    }

    pub fn accent_blue() -> Hsla {
        rgb(0x7aa2f7).into()
    }

    pub fn status_running() -> Hsla {
        rgb(0x7aa2f7).into()
    }

    pub fn status_waiting() -> Hsla {
        rgb(0xe0af68).into()
    }

    pub fn status_completed() -> Hsla {
        rgb(0x9ece6a).into()
    }

    pub fn status_error() -> Hsla {
        rgb(0xf7768e).into()
    }

    pub fn selection_bg() -> Hsla {
        rgba(0x3b599888).into()
    }

    pub fn overlay_backdrop() -> Hsla {
        rgba(0x070a10cc).into()
    }

    pub fn bg_modal() -> Hsla {
        rgb(0x141925).into()
    }

    pub fn bg_kbd() -> Hsla {
        rgb(0x232c42).into()
    }

    pub fn border_kbd() -> Hsla {
        rgb(0x364362).into()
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
