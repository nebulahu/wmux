use crate::ui::app_view::WmuxApp;
use crate::ui::theme::Theme;
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use wmux_protocol::model::{TabId, WorkspaceId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameTarget {
    Workspace(WorkspaceId),
    Tab(TabId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewWorkspaceField {
    Cwd,
    Name,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogCommand {
    RenameWorkspace {
        workspace_id: WorkspaceId,
        name: String,
    },
    RenameTab {
        tab_id: TabId,
        title: String,
    },
    CreateWorkspace {
        name: Option<String>,
        cwd: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogKeyOutcome {
    Consumed,
    PassToIme,
    Cancelled,
    Submit(DialogCommand),
}

#[derive(Debug, Clone)]
pub enum ActiveDialog {
    Rename {
        target: RenameTarget,
        value: String,
    },
    NewWorkspace {
        cwd: String,
        name: String,
        active_field: NewWorkspaceField,
    },
}

#[derive(Debug, Default, Clone)]
pub struct WorkspaceDialogController {
    active: Option<ActiveDialog>,
    ime_preedit: Option<String>,
    cursor: usize,
    selected_all: bool,
}

/// Resolves the initial directory pre-filled in the "New Workspace" dialog:
/// prefers the active workspace's cwd, then the first workspace's cwd, then
/// `config.default_cwd`, and finally the user's home directory.
pub fn resolve_default_new_workspace_cwd(
    active_ws_cwd: Option<&str>,
    first_ws_cwd: Option<&str>,
    config_default_cwd: Option<&str>,
) -> String {
    for raw in [active_ws_cwd, first_ws_cwd, config_default_cwd]
        .into_iter()
        .flatten()
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    dirs::home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

impl WorkspaceDialogController {
    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    pub fn active(&self) -> Option<&ActiveDialog> {
        self.active.as_ref()
    }

    pub fn ime_preedit(&self) -> Option<&str> {
        self.ime_preedit.as_deref()
    }

    pub fn is_selected_all(&self) -> bool {
        self.selected_all
    }

    pub fn cursor_pos(&self) -> usize {
        let len = self
            .active_field_text()
            .map(|s| s.chars().count())
            .unwrap_or(0);
        self.cursor.min(len)
    }

    pub fn active_field_text(&self) -> Option<&str> {
        match self.active.as_ref()? {
            ActiveDialog::Rename { value, .. } => Some(value.as_str()),
            ActiveDialog::NewWorkspace {
                cwd,
                name,
                active_field,
            } => match active_field {
                NewWorkspaceField::Cwd => Some(cwd.as_str()),
                NewWorkspaceField::Name => Some(name.as_str()),
            },
        }
    }

    pub fn set_cursor(&mut self, char_idx: usize) {
        let len = self
            .active_field_text()
            .map(|s| s.chars().count())
            .unwrap_or(0);
        self.cursor = char_idx.min(len);
        self.selected_all = false;
        self.ime_preedit = None;
    }

    pub fn select_all(&mut self) {
        let len = self
            .active_field_text()
            .map(|s| s.chars().count())
            .unwrap_or(0);
        self.cursor = len;
        self.selected_all = len > 0;
        self.ime_preedit = None;
    }

    pub fn selected_text_for_copy(&self) -> Option<&str> {
        let text = self.active_field_text()?;
        if text.is_empty() { None } else { Some(text) }
    }

    pub fn cut_selected_text(&mut self) -> Option<String> {
        let text = self.active_field_text()?.to_string();
        if text.is_empty() {
            return None;
        }
        if let Some(buf) = self.active_field_mut() {
            buf.clear();
        }
        self.cursor = 0;
        self.selected_all = false;
        self.ime_preedit = None;
        Some(text)
    }

    pub fn set_ime_preedit(&mut self, preedit: Option<String>) {
        let next = preedit.filter(|s| !s.is_empty());
        if next.is_some() && self.selected_all {
            if let Some(buf) = self.active_field_mut() {
                buf.clear();
            }
            self.cursor = 0;
            self.selected_all = false;
        }
        self.ime_preedit = next;
    }

    pub fn active_new_workspace_field(&self) -> Option<NewWorkspaceField> {
        match &self.active {
            Some(ActiveDialog::NewWorkspace { active_field, .. }) => Some(*active_field),
            _ => None,
        }
    }

    pub fn set_new_workspace_field(&mut self, field: NewWorkspaceField) {
        if let Some(ActiveDialog::NewWorkspace {
            cwd,
            name,
            active_field,
        }) = &mut self.active
        {
            let changed = *active_field != field;
            *active_field = field;
            if changed {
                self.cursor = match field {
                    NewWorkspaceField::Cwd => cwd.chars().count(),
                    NewWorkspaceField::Name => name.chars().count(),
                };
            }
            self.ime_preedit = None;
            self.selected_all = false;
        }
    }

    pub fn set_new_workspace_cwd(&mut self, next_cwd: String) {
        if let Some(ActiveDialog::NewWorkspace {
            cwd, active_field, ..
        }) = &mut self.active
        {
            self.cursor = next_cwd.chars().count();
            *cwd = next_cwd;
            *active_field = NewWorkspaceField::Cwd;
            self.ime_preedit = None;
            self.selected_all = false;
        }
    }

    pub fn open_rename_workspace(&mut self, workspace_id: WorkspaceId, current_name: String) {
        self.cursor = current_name.chars().count();
        self.ime_preedit = None;
        self.selected_all = false;
        self.active = Some(ActiveDialog::Rename {
            target: RenameTarget::Workspace(workspace_id),
            value: current_name,
        });
    }

    pub fn open_rename_tab(&mut self, tab_id: TabId, current_title: String) {
        self.cursor = current_title.chars().count();
        self.ime_preedit = None;
        self.selected_all = false;
        self.active = Some(ActiveDialog::Rename {
            target: RenameTarget::Tab(tab_id),
            value: current_title,
        });
    }

    pub fn open_new_workspace(&mut self, default_cwd: String) {
        self.cursor = default_cwd.chars().count();
        self.ime_preedit = None;
        self.selected_all = false;
        self.active = Some(ActiveDialog::NewWorkspace {
            cwd: default_cwd,
            name: String::new(),
            active_field: NewWorkspaceField::Cwd,
        });
    }

    pub fn close(&mut self) {
        self.active = None;
        self.ime_preedit = None;
        self.cursor = 0;
        self.selected_all = false;
    }

    fn active_field_mut(&mut self) -> Option<&mut String> {
        match self.active.as_mut()? {
            ActiveDialog::Rename { value, .. } => Some(value),
            ActiveDialog::NewWorkspace {
                cwd,
                name,
                active_field,
            } => match active_field {
                NewWorkspaceField::Cwd => Some(cwd),
                NewWorkspaceField::Name => Some(name),
            },
        }
    }

    pub fn commit_text(&mut self, text: &str) {
        self.ime_preedit = None;
        let sanitized = text.replace(['\r', '\n'], "");
        if sanitized.is_empty() {
            return;
        }
        let replace_all = self.selected_all;
        self.selected_all = false;
        let mut cursor = self.cursor;
        if let Some(buf) = self.active_field_mut() {
            if replace_all {
                buf.clear();
                cursor = 0;
            }
            let max_chars = buf.chars().count();
            cursor = cursor.min(max_chars);
            let byte_idx = char_to_byte_idx(buf, cursor);
            buf.insert_str(byte_idx, &sanitized);
            cursor += sanitized.chars().count();
        }
        self.cursor = cursor;
    }

    pub fn submit(&mut self) -> Option<DialogCommand> {
        let cmd = match self.active.as_ref()? {
            ActiveDialog::Rename { target, value } => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return None;
                }
                match *target {
                    RenameTarget::Workspace(workspace_id) => DialogCommand::RenameWorkspace {
                        workspace_id,
                        name: trimmed.to_string(),
                    },
                    RenameTarget::Tab(tab_id) => DialogCommand::RenameTab {
                        tab_id,
                        title: trimmed.to_string(),
                    },
                }
            }
            ActiveDialog::NewWorkspace { cwd, name, .. } => {
                let cwd = Some(cwd.trim().to_string()).filter(|s| !s.is_empty());
                let name = Some(name.trim().to_string()).filter(|s| !s.is_empty());
                DialogCommand::CreateWorkspace { name, cwd }
            }
        };
        self.close();
        Some(cmd)
    }

    pub fn handle_key(&mut self, key: &str, ctrl: bool, alt: bool) -> DialogKeyOutcome {
        if !self.is_open() {
            return DialogKeyOutcome::Consumed;
        }
        let lower = key.to_ascii_lowercase();
        match lower.as_str() {
            "escape" => {
                self.close();
                DialogKeyOutcome::Cancelled
            }
            "enter" => match self.submit() {
                Some(cmd) => DialogKeyOutcome::Submit(cmd),
                None => DialogKeyOutcome::Consumed,
            },
            "backspace" => {
                let clear_all = self.selected_all || ctrl;
                self.selected_all = false;
                let mut cursor = self.cursor;
                if let Some(buf) = self.active_field_mut() {
                    let len = buf.chars().count();
                    cursor = cursor.min(len);
                    if clear_all {
                        buf.clear();
                        cursor = 0;
                    } else if cursor > 0 {
                        let start_b = char_to_byte_idx(buf, cursor - 1);
                        let end_b = char_to_byte_idx(buf, cursor);
                        buf.replace_range(start_b..end_b, "");
                        cursor -= 1;
                    }
                }
                self.cursor = cursor;
                DialogKeyOutcome::Consumed
            }
            "delete" => {
                let clear_all = self.selected_all || ctrl;
                self.selected_all = false;
                let mut cursor = self.cursor;
                if let Some(buf) = self.active_field_mut() {
                    let len = buf.chars().count();
                    cursor = cursor.min(len);
                    if clear_all {
                        buf.clear();
                        cursor = 0;
                    } else if cursor < len {
                        let start_b = char_to_byte_idx(buf, cursor);
                        let end_b = char_to_byte_idx(buf, cursor + 1);
                        buf.replace_range(start_b..end_b, "");
                    }
                }
                self.cursor = cursor;
                DialogKeyOutcome::Consumed
            }
            "left" | "arrowleft" => {
                if self.selected_all {
                    self.cursor = 0;
                    self.selected_all = false;
                } else {
                    self.cursor = self.cursor_pos().saturating_sub(1);
                }
                DialogKeyOutcome::Consumed
            }
            "right" | "arrowright" => {
                let len = self
                    .active_field_text()
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                if self.selected_all {
                    self.cursor = len;
                    self.selected_all = false;
                } else {
                    self.cursor = (self.cursor_pos() + 1).min(len);
                }
                DialogKeyOutcome::Consumed
            }
            "home" => {
                self.cursor = 0;
                self.selected_all = false;
                DialogKeyOutcome::Consumed
            }
            "end" => {
                self.cursor = self
                    .active_field_text()
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                self.selected_all = false;
                DialogKeyOutcome::Consumed
            }
            "tab" => {
                if let Some(ActiveDialog::NewWorkspace {
                    cwd,
                    name,
                    active_field,
                }) = &mut self.active
                {
                    *active_field = match *active_field {
                        NewWorkspaceField::Cwd => NewWorkspaceField::Name,
                        NewWorkspaceField::Name => NewWorkspaceField::Cwd,
                    };
                    self.cursor = match *active_field {
                        NewWorkspaceField::Cwd => cwd.chars().count(),
                        NewWorkspaceField::Name => name.chars().count(),
                    };
                    self.ime_preedit = None;
                    self.selected_all = false;
                }
                DialogKeyOutcome::Consumed
            }
            "a" if ctrl && !alt => {
                self.select_all();
                DialogKeyOutcome::Consumed
            }
            "u" if ctrl && !alt => {
                self.selected_all = false;
                self.cursor = 0;
                if let Some(buf) = self.active_field_mut() {
                    buf.clear();
                }
                DialogKeyOutcome::Consumed
            }
            _ if !ctrl && !alt => DialogKeyOutcome::PassToIme,
            _ => DialogKeyOutcome::Consumed,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_editable_input_box(
    id_prefix: &'static str,
    text: &str,
    placeholder: &'static str,
    active: bool,
    cursor_pos: usize,
    preedit: &str,
    selected_all: bool,
    caret_height: f32,
    field: Option<NewWorkspaceField>,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let chars: Vec<char> = text.chars().collect();
    let char_count = chars.len();
    let clamped_cursor = cursor_pos.min(char_count);
    let is_empty = char_count == 0 && preedit.is_empty();

    let mut content = div()
        .id(SharedString::from(format!("{id_prefix}-box")))
        .w_full()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(6.0))
        .bg(Theme::bg_canvas())
        .border_1()
        .border_color(if active {
            Theme::accent_blue()
        } else {
            Theme::border_subtle()
        })
        .cursor_text()
        .flex()
        .flex_row()
        .items_center()
        .overflow_hidden()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                if ev.click_count >= 2 {
                    this.dialog_select_all_in_field(field, cx);
                } else {
                    this.dialog_set_cursor_in_field(field, char_count, cx);
                }
                cx.stop_propagation();
            }),
        );

    if is_empty {
        if active {
            content = content.child(div().w(px(2.0)).h(px(caret_height)).bg(Theme::accent_blue()));
        }
        content = content.child(
            div()
                .ml(if active { px(2.0) } else { px(0.0) })
                .text_color(Theme::text_muted())
                .child(placeholder),
        );
        return content;
    }

    let highlight_bg = if active && selected_all {
        Theme::selection_bg()
    } else {
        gpui::transparent_black()
    };

    for (idx, ch) in chars.iter().enumerate() {
        if active && idx == clamped_cursor {
            if !preedit.is_empty() {
                content = content.child(
                    div()
                        .bg(Theme::bg_card_active())
                        .text_color(Theme::text_primary())
                        .child(preedit.to_string()),
                );
            }
            content = content.child(div().w(px(2.0)).h(px(caret_height)).bg(Theme::accent_blue()));
        }
        let ch_str = ch.to_string();
        content = content.child(
            div()
                .id(SharedString::from(format!("{id_prefix}-ch-{idx}")))
                .bg(highlight_bg)
                .text_color(Theme::text_primary())
                .child(ch_str)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        if ev.click_count >= 2 {
                            this.dialog_select_all_in_field(field, cx);
                        } else {
                            this.dialog_set_cursor_in_field(field, idx, cx);
                        }
                        cx.stop_propagation();
                    }),
                ),
        );
    }

    if active && clamped_cursor == char_count {
        if !preedit.is_empty() {
            content = content.child(
                div()
                    .bg(Theme::bg_card_active())
                    .text_color(Theme::text_primary())
                    .child(preedit.to_string()),
            );
        }
        content = content.child(
            div()
                .w(px(2.0))
                .h(px(caret_height))
                .ml(px(0.5))
                .bg(Theme::accent_blue()),
        );
    }

    content
}

pub fn render_workspace_dialog(
    dialogs: &WorkspaceDialogController,
    first_ws_cwd: Option<String>,
    cx: &mut Context<WmuxApp>,
) -> impl IntoElement {
    let preedit = dialogs.ime_preedit().unwrap_or("").to_string();
    let selected_all = dialogs.is_selected_all();
    let cursor_pos = dialogs.cursor_pos();

    let card = match dialogs.active() {
        Some(ActiveDialog::Rename { target, value }) => {
            let (title, hint) = match target {
                RenameTarget::Workspace(_) => (
                    "重命名 Workspace",
                    "Enter 确认 · Esc 取消 · 双击或 Ctrl+A 全选 · 点击或方向键移光标",
                ),
                RenameTarget::Tab(_) => (
                    "重命名 Tab 标签",
                    "Enter 确认 · Esc 取消 · 双击或 Ctrl+A 全选 · 点击或方向键移光标",
                ),
            };

            div()
                .id("dialog-rename-card")
                .w(px(460.0))
                .p(px(18.0))
                .rounded(px(10.0))
                .bg(Theme::bg_sidebar())
                .border_1()
                .border_color(Theme::border_focus())
                .font_family("Microsoft YaHei UI")
                .flex()
                .flex_col()
                .gap(px(12.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(Theme::text_primary())
                        .child(title),
                )
                .child(
                    div().text_sm().child(render_editable_input_box(
                        "rename",
                        value,
                        "请输入名称...",
                        true,
                        cursor_pos,
                        &preedit,
                        selected_all,
                        15.0,
                        None,
                        cx,
                    )),
                )
                .child(div().text_xs().text_color(Theme::text_muted()).child(hint))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("btn-dialog-cancel")
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .bg(Theme::bg_card())
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(Theme::text_secondary())
                                .child("取消 (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_workspace_dialog(window, cx);
                                })),
                        )
                        .child(
                            div()
                                .id("btn-dialog-confirm")
                                .px(px(14.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .bg(Theme::accent_blue())
                                .cursor_pointer()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("保存 (Enter)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_workspace_dialog(window, cx);
                                })),
                        ),
                )
        }
        Some(ActiveDialog::NewWorkspace {
            cwd,
            name,
            active_field,
        }) => {
            let cwd_active = *active_field == NewWorkspaceField::Cwd;
            let name_active = *active_field == NewWorkspaceField::Name;
            let home_cwd = dirs::home_dir().map(|p| p.to_string_lossy().into_owned());

            div()
                .id("dialog-new-ws-card")
                .w(px(520.0))
                .p(px(18.0))
                .rounded(px(10.0))
                .bg(Theme::bg_sidebar())
                .border_1()
                .border_color(Theme::border_focus())
                .font_family("Microsoft YaHei UI")
                .flex()
                .flex_col()
                .gap(px(12.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(Theme::text_primary())
                        .child("新建 Workspace"),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            div()
                                .text_xs()
                                .text_color(Theme::text_secondary())
                                .child("工作目录路径（默认沿用当前/首个窗口目录，可直接修改或粘贴）"),
                        )
                        .child(
                            div().text_xs().child(render_editable_input_box(
                                "new-ws-cwd",
                                cwd,
                                "例如 E:\\Projects\\my-app",
                                cwd_active,
                                if cwd_active { cursor_pos } else { 0 },
                                if cwd_active { &preedit } else { "" },
                                cwd_active && selected_all,
                                14.0,
                                Some(NewWorkspaceField::Cwd),
                                cx,
                            )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .children(first_ws_cwd.map(|p| {
                            let path_clone = p.clone();
                            div()
                                .id("btn-use-first-cwd")
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .bg(Theme::bg_card())
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(Theme::text_secondary())
                                .child("沿用首个窗口目录")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_new_workspace_cwd(path_clone.clone(), cx);
                                }))
                        }))
                        .children(home_cwd.map(|p| {
                            let path_clone = p.clone();
                            div()
                                .id("btn-use-home-cwd")
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .bg(Theme::bg_card())
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(Theme::text_secondary())
                                .child("用户主目录")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_new_workspace_cwd(path_clone.clone(), cx);
                                }))
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            div()
                                .text_xs()
                                .text_color(Theme::text_secondary())
                                .child("Workspace 名称（可选，留空自动取目录名，按 Tab 切换）"),
                        )
                        .child(
                            div().text_xs().child(render_editable_input_box(
                                "new-ws-name",
                                name,
                                "例如 后端服务 / Frontend",
                                name_active,
                                if name_active { cursor_pos } else { 0 },
                                if name_active { &preedit } else { "" },
                                name_active && selected_all,
                                14.0,
                                Some(NewWorkspaceField::Name),
                                cx,
                            )),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(Theme::text_muted())
                        .child("Enter 创建 · Tab 切换 · 双击或 Ctrl+A 全选 · 点击/方向键移光标"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("btn-new-ws-cancel")
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .bg(Theme::bg_card())
                                .hover(|s| s.bg(Theme::bg_card_hover()))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(Theme::text_secondary())
                                .child("取消 (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_workspace_dialog(window, cx);
                                })),
                        )
                        .child(
                            div()
                                .id("btn-new-ws-create")
                                .px(px(14.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .bg(Theme::accent_blue())
                                .cursor_pointer()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(Theme::bg_canvas())
                                .child("创建 (Enter)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_workspace_dialog(window, cx);
                                })),
                        ),
                )
        }
        None => div().id("dialog-empty"),
    };

    div()
        .id("workspace-dialog-backdrop")
        .absolute()
        .inset_0()
        .bg(gpui::rgba(0x0608_0db8))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_workspace_dialog(window, cx);
                cx.stop_propagation();
            }),
        )
        .child(card)
}
