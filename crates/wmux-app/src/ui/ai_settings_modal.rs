use crate::ai::AI_PROVIDER_PRESETS;
use crate::config::{AiConfig, AiPermissionMode, AiProtocol};
use crate::ui::ai_session::char_to_byte;
use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiSettingsField {
    BaseUrl,
    Model,
    ApiKey,
}

#[derive(Debug, Clone)]
pub struct AiSettingsModal {
    pub protocol: AiProtocol,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub auto_approve_safe: bool,
    pub permission_mode: AiPermissionMode,
    pub sidebar_width: u16,
    pub active_field: AiSettingsField,
    pub cursor: usize,
    pub selected_all: bool,
    pub reveal_key: bool,
    pub ime_preedit: Option<String>,
}

impl AiSettingsModal {
    pub fn from_config(cfg: &AiConfig) -> Self {
        let eff = cfg.effective_config();
        let cursor = eff.api_key.chars().count();
        let active_field = if eff.api_key.trim().is_empty() && !eff.is_local_endpoint() {
            AiSettingsField::ApiKey
        } else {
            AiSettingsField::BaseUrl
        };
        let init_cursor = match active_field {
            AiSettingsField::BaseUrl => eff.base_url.chars().count(),
            AiSettingsField::Model => eff.model.chars().count(),
            AiSettingsField::ApiKey => cursor,
        };
        Self {
            protocol: eff.protocol,
            base_url: eff.base_url,
            model: eff.model,
            api_key: eff.api_key,
            auto_approve_safe: cfg.auto_approve_safe,
            permission_mode: cfg.effective_permission_mode(),
            sidebar_width: cfg.sidebar_width,
            active_field,
            cursor: init_cursor,
            selected_all: false,
            reveal_key: false,
            ime_preedit: None,
        }
    }

    pub fn to_config(&self, enabled: bool) -> AiConfig {
        AiConfig {
            enabled,
            protocol: self.protocol,
            base_url: self.base_url.trim().to_string(),
            model: self.model.trim().to_string(),
            api_key: self.api_key.trim().to_string(),
            auto_approve_safe: self.permission_mode != AiPermissionMode::Manual,
            permission_mode: Some(self.permission_mode),
            sidebar_width: self.sidebar_width.clamp(280, 640),
            ..AiConfig::default()
        }
    }

    pub fn apply_preset(&mut self, protocol: AiProtocol, base_url: &str, model: &str) {
        self.protocol = protocol;
        self.base_url = base_url.to_string();
        self.model = model.to_string();
        self.active_field = AiSettingsField::ApiKey;
        self.cursor = self.api_key.chars().count();
        self.selected_all = false;
        self.ime_preedit = None;
    }

    pub fn set_field(&mut self, field: AiSettingsField) {
        self.active_field = field;
        self.cursor = self.active_text().chars().count();
        self.selected_all = false;
        self.ime_preedit = None;
    }

    pub fn active_text(&self) -> &str {
        match self.active_field {
            AiSettingsField::BaseUrl => &self.base_url,
            AiSettingsField::Model => &self.model,
            AiSettingsField::ApiKey => &self.api_key,
        }
    }

    fn active_text_mut(&mut self) -> &mut String {
        match self.active_field {
            AiSettingsField::BaseUrl => &mut self.base_url,
            AiSettingsField::Model => &mut self.model,
            AiSettingsField::ApiKey => &mut self.api_key,
        }
    }

    pub fn commit_text(&mut self, raw: &str) {
        self.ime_preedit = None;
        let clean = raw.replace(['\r', '\n'], "");
        if clean.is_empty() {
            return;
        }
        if self.selected_all {
            self.active_text_mut().clear();
            self.cursor = 0;
            self.selected_all = false;
        }
        let cursor = self.cursor.min(self.active_text().chars().count());
        let buf = self.active_text_mut();
        let byte_idx = char_to_byte(buf, cursor);
        buf.insert_str(byte_idx, &clean);
        self.cursor = cursor + clean.chars().count();
    }

    pub fn handle_key(&mut self, key: &str, ctrl: bool, alt: bool) -> AiDialogKeyOutcome {
        if alt {
            return AiDialogKeyOutcome::Consumed;
        }
        if ctrl {
            if key.eq_ignore_ascii_case("a") {
                let len = self.active_text().chars().count();
                self.cursor = len;
                self.selected_all = len > 0;
                return AiDialogKeyOutcome::Consumed;
            }
            return AiDialogKeyOutcome::Consumed;
        }
        match key.to_ascii_lowercase().as_str() {
            "escape" => AiDialogKeyOutcome::Cancel,
            "enter" => AiDialogKeyOutcome::Save,
            "tab" => {
                let next = match self.active_field {
                    AiSettingsField::BaseUrl => AiSettingsField::Model,
                    AiSettingsField::Model => AiSettingsField::ApiKey,
                    AiSettingsField::ApiKey => AiSettingsField::BaseUrl,
                };
                self.set_field(next);
                AiDialogKeyOutcome::Consumed
            }
            "backspace" => {
                if self.selected_all {
                    self.active_text_mut().clear();
                    self.cursor = 0;
                    self.selected_all = false;
                } else if self.cursor > 0 {
                    let cur = self.cursor;
                    let buf = self.active_text_mut();
                    let start = char_to_byte(buf, cur - 1);
                    let end = char_to_byte(buf, cur);
                    buf.replace_range(start..end, "");
                    self.cursor = cur - 1;
                }
                AiDialogKeyOutcome::Consumed
            }
            "delete" => {
                let len = self.active_text().chars().count();
                if self.selected_all {
                    self.active_text_mut().clear();
                    self.cursor = 0;
                    self.selected_all = false;
                } else if self.cursor < len {
                    let cur = self.cursor;
                    let buf = self.active_text_mut();
                    let start = char_to_byte(buf, cur);
                    let end = char_to_byte(buf, cur + 1);
                    buf.replace_range(start..end, "");
                }
                AiDialogKeyOutcome::Consumed
            }
            "left" | "arrowleft" => {
                self.selected_all = false;
                self.cursor = self.cursor.saturating_sub(1);
                AiDialogKeyOutcome::Consumed
            }
            "right" | "arrowright" => {
                let len = self.active_text().chars().count();
                self.selected_all = false;
                self.cursor = (self.cursor + 1).min(len);
                AiDialogKeyOutcome::Consumed
            }
            "home" => {
                self.selected_all = false;
                self.cursor = 0;
                AiDialogKeyOutcome::Consumed
            }
            "end" => {
                self.selected_all = false;
                self.cursor = self.active_text().chars().count();
                AiDialogKeyOutcome::Consumed
            }
            _ => AiDialogKeyOutcome::PassToIme,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiDialogKeyOutcome {
    Consumed,
    PassToIme,
    Cancel,
    Save,
}


/// Renders the modal dialog for configuring OpenAI-compatible AI endpoints (Bailian Qwen, DeepSeek, OpenAI, Ollama).
pub fn render_ai_settings_modal(
    modal: &AiSettingsModal,
    current_cfg: &AiConfig,
    cursor_visible: bool,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let render_field = |id: &'static str,
                        label: &'static str,
                        value: &str,
                        field: AiSettingsField,
                        masked: bool,
                        cx: &mut Context<WmuxApp>| {
        let is_active = modal.active_field == field;
        let shown: String = if masked && !value.is_empty() {
            "•".repeat(value.chars().count().min(36))
        } else {
            value.to_string()
        };
        let cur = if is_active {
            modal.cursor.min(shown.chars().count())
        } else {
            shown.chars().count()
        };
        let b_idx = char_to_byte(&shown, cur);
        let before = shown[..b_idx].to_string();
        let after = shown[b_idx..].to_string();

        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .font_family(Theme::UI_FONT_FAMILY)
                    .text_xs()
                    .text_color(Theme::text_secondary())
                    .child(label),
            )
            .child(
                div()
                    .id(id)
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .bg(if is_active && modal.selected_all {
                        Theme::selection_bg()
                    } else {
                        Theme::bg_input()
                    })
                    .border_1()
                    .border_color(if is_active {
                        Theme::border_focus()
                    } else {
                        Theme::border_subtle()
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .text_xs()
                    .text_color(Theme::text_primary())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(m) = &mut this.ai.settings_modal {
                            m.set_field(field);
                            cx.notify();
                        }
                    }))
                    .child(before)
                    .when(is_active && cursor_visible, |el| {
                        el.child(div().w(px(2.0)).h(px(14.0)).bg(Theme::accent_blue()))
                    })
                    .child(after),
            )
    };

    crate::ui::primitives::modal_backdrop("ai-settings-backdrop")
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_ai_settings(window, cx);
            }),
        )
        .child(
            crate::ui::primitives::modal_card("ai-settings-card", 512.0)
                .p(px(20.0))
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_family(Theme::UI_FONT_FAMILY)
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::text_primary())
                                .child("✦ AI 工作台智能体配置（OpenAI / Claude / Gemini）"),
                        )
                        .child(
                            div()
                                .id("btn-close-ai-settings")
                                .cursor_pointer()
                                .px(px(6.0))
                                .text_color(Theme::text_muted())
                                .hover(|s| s.text_color(Theme::text_primary()))
                                .child("×")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_ai_settings(window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .children(AI_PROVIDER_PRESETS.iter().enumerate().map(
                            |(idx, (name, proto, url, model_name))| {
                                let proto = *proto;
                                let u = (*url).to_string();
                                let m = (*model_name).to_string();
                                div()
                                    .id(SharedString::from(format!("ai-preset-{idx}")))
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .cursor_pointer()
                                    .bg(Theme::bg_card())
                                    .border_1()
                                    .border_color(Theme::border_subtle())
                                    .hover(|s| {
                                        s.bg(Theme::bg_card_active())
                                            .border_color(Theme::accent_blue())
                                    })
                                    .font_family(Theme::UI_FONT_FAMILY)
                                    .text_xs()
                                    .text_color(Theme::accent_blue())
                                    .child(*name)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(modal) = &mut this.ai.settings_modal {
                                            modal.apply_preset(proto, &u, &m);
                                            cx.notify();
                                        }
                                    }))
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .font_family(Theme::UI_FONT_FAMILY)
                        .text_xs()
                        .child(div().text_color(Theme::text_secondary()).child("通信协议:"))
                        .children(
                            [
                                AiProtocol::OpenAiCompatible,
                                AiProtocol::AnthropicMessages,
                                AiProtocol::Gemini,
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(idx, proto)| {
                                let selected = modal.protocol == proto;
                                div()
                                    .id(SharedString::from(format!("ai-proto-{idx}")))
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(if selected {
                                        Theme::bg_card_active()
                                    } else {
                                        Theme::bg_card()
                                    })
                                    .border_1()
                                    .border_color(if selected {
                                        Theme::accent_blue()
                                    } else {
                                        Theme::border_subtle()
                                    })
                                    .text_color(if selected {
                                        Theme::accent_blue()
                                    } else {
                                        Theme::text_secondary()
                                    })
                                    .child(proto.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(m) = &mut this.ai.settings_modal {
                                            m.protocol = proto;
                                            cx.notify();
                                        }
                                    }))
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .font_family(Theme::UI_FONT_FAMILY)
                        .text_xs()
                        .child(div().text_color(Theme::text_secondary()).child("执行权限:"))
                        .children(
                            [
                                AiPermissionMode::Manual,
                                AiPermissionMode::AutoSafe,
                                AiPermissionMode::FullAuto,
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(idx, mode)| {
                                let selected = modal.permission_mode == mode;
                                let active_color = match mode {
                                    AiPermissionMode::Manual => Theme::text_primary(),
                                    AiPermissionMode::AutoSafe => Theme::status_completed(),
                                    AiPermissionMode::FullAuto => Theme::status_waiting(),
                                };
                                div()
                                    .id(SharedString::from(format!("ai-perm-mode-{idx}")))
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(if selected {
                                        Theme::bg_card_active()
                                    } else {
                                        Theme::bg_card()
                                    })
                                    .border_1()
                                    .border_color(if selected {
                                        active_color
                                    } else {
                                        Theme::border_subtle()
                                    })
                                    .text_color(if selected {
                                        active_color
                                    } else {
                                        Theme::text_secondary()
                                    })
                                    .child(if mode == AiPermissionMode::FullAuto {
                                        "⚡ 全自动"
                                    } else {
                                        mode.label()
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(m) = &mut this.ai.settings_modal {
                                            m.permission_mode = mode;
                                            m.auto_approve_safe = mode != AiPermissionMode::Manual;
                                            cx.notify();
                                        }
                                    }))
                            }),
                        ),
                )
                .child(render_field(
                    "ai-field-url",
                    "接口地址 (Base URL)",
                    &modal.base_url,
                    AiSettingsField::BaseUrl,
                    false,
                    cx,
                ))
                .child(render_field(
                    "ai-field-model",
                    "模型名称 (Model)",
                    &modal.model,
                    AiSettingsField::Model,
                    false,
                    cx,
                ))
                .child(render_field(
                    "ai-field-key",
                    "API Key（留空则自动读取环境变量 WMUX_AI_API_KEY / ANTHROPIC_API_KEY / GEMINI_API_KEY / OPENAI_API_KEY 等）",
                    &modal.api_key,
                    AiSettingsField::ApiKey,
                    !modal.reveal_key,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .font_family(Theme::UI_FONT_FAMILY)
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .child(format!("当前生效密钥状态: {}", current_cfg.masked_api_key()))
                        .child(
                            div()
                                .id("btn-toggle-reveal-key")
                                .cursor_pointer()
                                .text_color(Theme::accent_blue())
                                .child(if modal.reveal_key {
                                    "隐藏密钥"
                                } else {
                                    "显示明文"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(m) = &mut this.ai.settings_modal {
                                        m.reveal_key = !m.reveal_key;
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(4.0))
                        .child(
                            div()
                                .id("btn-cancel-ai-cfg")
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .bg(Theme::bg_card())
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .font_family(Theme::UI_FONT_FAMILY)
                                .text_xs()
                                .text_color(Theme::text_secondary())
                                .child("取消 (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_ai_settings(window, cx);
                                })),
                        )
                        .child(
                            div()
                                .id("btn-save-ai-cfg")
                                .px(px(14.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .bg(Theme::accent_blue())
                                .font_family(Theme::UI_FONT_FAMILY)
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("保存配置 (Enter)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_ai_settings_modal(window, cx);
                                })),
                        ),
                ),
        )
}
