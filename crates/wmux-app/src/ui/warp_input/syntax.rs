//! Lightweight shell command-line syntax tokenizer and theme-mapped token colors.

use crate::ui::theme::Theme;
use gpui::Hsla;
use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandTokenKind {
    Command,
    Flag,
    StringLit,
    Operator,
    Variable,
    Comment,
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandTokenSpan {
    pub range: Range<usize>,
    pub kind: CommandTokenKind,
}

/// Lightweight, UTF-8-safe syntax highlighter for shell commands in the Warp input box.
pub fn tokenize_command_line(line: &str, is_first_line: bool) -> Vec<CommandTokenSpan> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return Vec::new();
    }

    let mut spans = Vec::new();
    let mut i = 0usize;
    let mut expect_command = is_first_line;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            let start = i;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            spans.push(CommandTokenSpan {
                range: start..i,
                kind: CommandTokenKind::Plain,
            });
            continue;
        }

        // Comment (`# ...` at token boundary)
        if b == b'#' {
            spans.push(CommandTokenSpan {
                range: i..len,
                kind: CommandTokenKind::Comment,
            });
            break;
        }

        // Quoted strings (`"..."`, `'...'`, `` `...` ``)
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            while i < len {
                if quote != b'\'' && bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(CommandTokenSpan {
                range: start..i,
                kind: CommandTokenKind::StringLit,
            });
            expect_command = false;
            continue;
        }

        // Shell operators (`|`, `||`, `&&`, `&`, `;`, `>>`, `>`, `<`)
        if matches!(b, b'|' | b'&' | b';' | b'>' | b'<') {
            let start = i;
            if (b == b'|' || b == b'&' || b == b'>') && i + 1 < len && bytes[i + 1] == b {
                i += 2;
            } else {
                i += 1;
            }
            let op_resets_cmd = matches!(b, b'|' | b'&' | b';');
            spans.push(CommandTokenSpan {
                range: start..i,
                kind: CommandTokenKind::Operator,
            });
            if op_resets_cmd {
                expect_command = true;
            }
            continue;
        }

        // Regular token (advance by UTF-8 chars until whitespace/operator/quote)
        let start = i;
        while i < len {
            let cur = bytes[i];
            if cur.is_ascii_whitespace() || matches!(cur, b'|' | b'&' | b';' | b'>' | b'<') {
                break;
            }
            let ch = line[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
        let token = &line[start..i];
        let kind = if expect_command {
            // Handle leading env assignment like `RUST_LOG=debug cargo test`
            if token.contains('=')
                && !token.starts_with('-')
                && !token.starts_with('=')
                && token
                    .split('=')
                    .next()
                    .is_some_and(|lhs| lhs.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            {
                CommandTokenKind::Variable
            } else {
                expect_command = false;
                CommandTokenKind::Command
            }
        } else if token.starts_with('-') && token.len() > 1 {
            CommandTokenKind::Flag
        } else if token.starts_with('$')
            || (token.starts_with('%') && token.ends_with('%') && token.len() > 2)
        {
            CommandTokenKind::Variable
        } else {
            CommandTokenKind::Plain
        };
        spans.push(CommandTokenSpan {
            range: start..i,
            kind,
        });
    }

    spans
}

pub(super) fn command_token_color(kind: CommandTokenKind) -> Hsla {
    match kind {
        CommandTokenKind::Command => Theme::accent_blue(),
        CommandTokenKind::Flag => Theme::status_waiting(),
        CommandTokenKind::StringLit => Theme::status_completed(),
        CommandTokenKind::Operator => Theme::status_running(),
        CommandTokenKind::Variable => Theme::status_error(),
        CommandTokenKind::Comment => Theme::text_muted(),
        CommandTokenKind::Plain => Theme::text_primary(),
    }
}
