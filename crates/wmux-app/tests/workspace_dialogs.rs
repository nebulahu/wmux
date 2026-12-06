use wmux_app::ui::workspace_dialogs::{
    DialogCommand, DialogKeyOutcome, NewWorkspaceField, WorkspaceDialogController,
    resolve_default_new_workspace_cwd,
};
use wmux_protocol::model::{TabId, WorkspaceId};

#[test]
fn new_workspace_dialog_inherits_first_or_active_cwd_and_allows_custom_path_and_name() {
    // Inherits active workspace cwd first, then first workspace cwd, then config default.
    assert_eq!(
        resolve_default_new_workspace_cwd(
            Some("E:\\work\\active"),
            Some("E:\\work\\first"),
            Some("E:\\work\\cfg"),
        ),
        "E:\\work\\active"
    );
    assert_eq!(
        resolve_default_new_workspace_cwd(None, Some("E:\\work\\first"), Some("E:\\work\\cfg")),
        "E:\\work\\first"
    );
    assert_eq!(
        resolve_default_new_workspace_cwd(None, None, Some("E:\\work\\cfg")),
        "E:\\work\\cfg"
    );

    // Quick path: open dialog with inherited path and press Enter immediately.
    let mut ctrl = WorkspaceDialogController::default();
    ctrl.open_new_workspace("E:\\work\\first".to_string());
    assert!(ctrl.is_open());
    assert_eq!(ctrl.handle_key("enter", false, false), DialogKeyOutcome::Submit(DialogCommand::CreateWorkspace {
        name: None,
        cwd: Some("E:\\work\\first".to_string()),
        worktree_branch: None,
    }));
    assert!(!ctrl.is_open());

    // Custom path + Chinese name via IME commit.
    ctrl.open_new_workspace("E:\\work\\first".to_string());
    assert_eq!(ctrl.handle_key("u", true, false), DialogKeyOutcome::Consumed); // Ctrl+U clears field
    ctrl.commit_text("D:\\repos\\web");
    assert_eq!(ctrl.handle_key("tab", false, false), DialogKeyOutcome::Consumed);
    assert_eq!(ctrl.active_new_workspace_field(), Some(NewWorkspaceField::Name));
    ctrl.commit_text("前端项目");
    assert_eq!(
        ctrl.handle_key("enter", false, false),
        DialogKeyOutcome::Submit(DialogCommand::CreateWorkspace {
            name: Some("前端项目".to_string()),
            cwd: Some("D:\\repos\\web".to_string()),
            worktree_branch: None,
        })
    );
}

#[test]
fn rename_workspace_and_tab_capture_input_support_cjk_and_cancel_on_escape() {
    let mut ctrl = WorkspaceDialogController::default();
    let ws_id = WorkspaceId::new();
    let tab_id = TabId::new();

    // Workspace rename: backspace + Chinese text + Enter submits trimmed name.
    ctrl.open_rename_workspace(ws_id, "Administrator".to_string());
    assert_eq!(ctrl.handle_key("u", true, false), DialogKeyOutcome::Consumed);
    ctrl.set_ime_preedit(Some("houduan".to_string()));
    assert_eq!(ctrl.ime_preedit(), Some("houduan"));
    ctrl.commit_text("后端服务");
    assert_eq!(ctrl.ime_preedit(), None);
    // Plain character key passes through to OS IME rather than leaking to PTY.
    assert_eq!(ctrl.handle_key("a", false, false), DialogKeyOutcome::PassToIme);
    assert_eq!(
        ctrl.handle_key("enter", false, false),
        DialogKeyOutcome::Submit(DialogCommand::RenameWorkspace {
            workspace_id: ws_id,
            name: "后端服务".to_string(),
        })
    );
    assert!(!ctrl.is_open());

    // Tab rename: backspace edits UTF-8 cleanly and Escape cancels without submitting.
    ctrl.open_rename_tab(tab_id, "main".to_string());
    assert_eq!(ctrl.handle_key("backspace", false, false), DialogKeyOutcome::Consumed);
    assert_eq!(ctrl.handle_key("escape", false, false), DialogKeyOutcome::Cancelled);
    assert!(!ctrl.is_open());
}

#[test]
fn dialog_inputs_support_ctrl_a_select_all_replace_delete_and_cut() {
    let mut ctrl = WorkspaceDialogController::default();
    let ws_id = WorkspaceId::new();

    // Ctrl+A then Backspace clears entire field.
    ctrl.open_rename_workspace(ws_id, "Administrator".to_string());
    assert!(!ctrl.is_selected_all());
    assert_eq!(ctrl.handle_key("a", true, false), DialogKeyOutcome::Consumed);
    assert!(ctrl.is_selected_all());
    assert_eq!(ctrl.selected_text_for_copy(), Some("Administrator"));
    assert_eq!(ctrl.handle_key("backspace", false, false), DialogKeyOutcome::Consumed);
    assert!(!ctrl.is_selected_all());
    assert_eq!(ctrl.active_field_text(), Some(""));

    // Ctrl+A then typing/pasting replaces entire field.
    ctrl.commit_text("old-name");
    assert_eq!(ctrl.handle_key("a", true, false), DialogKeyOutcome::Consumed);
    ctrl.commit_text("后端项目");
    assert!(!ctrl.is_selected_all());
    assert_eq!(ctrl.active_field_text(), Some("后端项目"));

    // Ctrl+A then cut returns selected text and clears field.
    assert_eq!(ctrl.handle_key("a", true, false), DialogKeyOutcome::Consumed);
    assert_eq!(ctrl.cut_selected_text(), Some("后端项目".to_string()));
    assert_eq!(ctrl.active_field_text(), Some(""));
    assert!(!ctrl.is_selected_all());
}

#[test]
fn dialog_inputs_support_clicking_cursor_position_arrow_editing_and_double_click_select_all() {
    let mut ctrl = WorkspaceDialogController::default();
    let ws_id = WorkspaceId::new();

    ctrl.open_rename_workspace(ws_id, "后端服务".to_string());
    assert_eq!(ctrl.cursor_pos(), 4);

    // Click to place cursor between "后端" and "服务" (char index 2), then insert "API".
    ctrl.set_cursor(2);
    assert_eq!(ctrl.cursor_pos(), 2);
    ctrl.commit_text("API");
    assert_eq!(ctrl.active_field_text(), Some("后端API服务"));
    assert_eq!(ctrl.cursor_pos(), 5);

    // Delete removes the character at cursor ('服'), Left + Backspace removes 'I'.
    assert_eq!(ctrl.handle_key("delete", false, false), DialogKeyOutcome::Consumed);
    assert_eq!(ctrl.active_field_text(), Some("后端API务"));
    assert_eq!(ctrl.handle_key("left", false, false), DialogKeyOutcome::Consumed);
    assert_eq!(ctrl.cursor_pos(), 4);
    assert_eq!(ctrl.handle_key("backspace", false, false), DialogKeyOutcome::Consumed);
    assert_eq!(ctrl.active_field_text(), Some("后端AI务"));
    assert_eq!(ctrl.cursor_pos(), 3);

    // Home/End jump to start and end.
    assert_eq!(ctrl.handle_key("home", false, false), DialogKeyOutcome::Consumed);
    assert_eq!(ctrl.cursor_pos(), 0);
    assert_eq!(ctrl.handle_key("end", false, false), DialogKeyOutcome::Consumed);
    assert_eq!(ctrl.cursor_pos(), 5);

    // Double-click select_all selects all; single-click set_cursor clears selection.
    ctrl.select_all();
    assert!(ctrl.is_selected_all());
    ctrl.set_cursor(1);
    assert!(!ctrl.is_selected_all());
    assert_eq!(ctrl.cursor_pos(), 1);
}
