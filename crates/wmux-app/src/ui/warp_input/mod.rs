//! Universal Warp Input dock: shell delimiter/multiline formatting, syntax tokenization,
//! pure headless text editor state machine, completion/history engine, and GPUI rendering.

mod completion;
mod editor;
mod render;
mod shell;
mod syntax;

pub use completion::{compute_completions, search_history};
pub use editor::{
    CompletionItem, CompletionKind, CompletionState, ResolvedInputKind, ReverseSearchMatch,
    ReverseSearchState, WarpInputGeometry, WarpInputMode, WarpInputState, WarpLineGeometry,
    classify_universal_input_kind, next_grapheme_boundary, next_word_boundary,
    prev_grapheme_boundary, prev_word_boundary,
};
pub use render::{WarpInputHandlers, WarpInputRenderProps, render_warp_input_dock};
pub use shell::{
    ShellKind, WarpInputAction, detect_shell_continuation_prompt, detect_unclosed_shell_delimiter,
    format_submission_for_shell, format_submission_for_shell_with_options, should_use_warp_input,
};
pub use syntax::{CommandTokenKind, CommandTokenSpan, tokenize_command_line};

pub(super) const MAX_UNDO_STEPS: usize = 128;
pub(super) const MAX_HISTORY_ENTRIES: usize = 500;
pub(super) const MAX_VISIBLE_LINES: usize = 6;
pub(super) const MAX_DIR_SCAN_ENTRIES: usize = 256;
pub(super) const MAX_COMPLETION_ITEMS: usize = 30;
pub(super) const MAX_COMPLETION_VISIBLE_ROWS: usize = 8;
pub(super) const MAX_REVERSE_SEARCH_RESULTS: usize = 50;
pub(super) const MAX_REVERSE_SEARCH_VISIBLE_ROWS: usize = 6;
