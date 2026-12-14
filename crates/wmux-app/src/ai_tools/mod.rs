//! Local tool definitions, workspace path policies, direct/git/fs executors,
//! and atomic diff/patch/undo engine.

mod exec;
mod patch;
mod path_policy;
mod schemas;

pub use exec::{
    DirectCommandPlan, DirectCommandResult, evaluate_run_command_risk,
    execute_direct_shell_command, execute_git_inspect, execute_list_directory, execute_read_file,
    execute_search_files, format_blocks_list, format_panes_list, plan_direct_shell_command,
    wrap_cmd_completion_command,
};
pub use patch::{
    DiffLine, DiffLineKind, FileUndoEntry, PreparedFilePatch, apply_prepared_patch,
    check_write_patch_freshness, check_write_path_access, compute_line_diff, prepare_edit_file,
    prepare_write_file, undo_file_patch,
};
pub use path_policy::{
    PathAccess, check_read_path_access, detect_pane_busy_reason, extract_prompt_cwd_from_screen,
    is_sensitive_filename, is_within_workspace, msys_path_to_windows, normalize_path,
    resolve_effective_cwd, resolve_pane_in_workspace, resolve_target_path, sanitize_cwd_string,
};
pub use schemas::{
    builtin_tool_definitions, is_readonly_tool_name, readonly_tool_definitions,
    search_mcp_tools_definition, search_symbols_tool_definition,
};

pub const MAX_TOOL_READ_LINES: usize = 200;
pub const MAX_TOOL_OUTPUT_BYTES: usize = 8 * 1024;
pub(crate) const MAX_READ_FILE_BYTES: u64 = 512 * 1024;
pub(crate) const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_SEARCH_SCANNED_FILES: usize = 2000;
pub(crate) const MAX_SEARCH_MATCHES: usize = 80;
pub(crate) const MAX_DIR_ENTRIES: usize = 150;

pub(crate) const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".next",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    ".cargo",
];
