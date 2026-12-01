use wmux_protocol::model::TerminalCell;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedUrl {
    /// Inclusive start `(col, row)` in visible screen coordinates.
    pub start: (usize, usize),
    /// Inclusive end `(col, row)` in visible screen coordinates.
    pub end: (usize, usize),
    /// Validated `http://` or `https://` target URL.
    pub url: String,
}

impl DetectedUrl {
    pub fn contains(&self, col: usize, row: usize) -> bool {
        let (sc, sr) = self.start;
        let (ec, er) = self.end;
        if row < sr || row > er {
            return false;
        }
        if sr == er {
            col >= sc && col <= ec
        } else if row == sr {
            col >= sc
        } else if row == er {
            col <= ec
        } else {
            true
        }
    }
}

/// Strictly validates that a URL uses `http://` or `https://`, has a non-empty host,
/// and contains no control characters before handing it to Win32 `ShellExecuteW`.
pub fn validate_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return None;
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.starts_with("www.") && trimmed.len() > 5 {
        format!("https://{trimmed}")
    } else {
        return None;
    };

    let after_scheme = normalized
        .strip_prefix("https://")
        .or_else(|| normalized.strip_prefix("http://"))?;
    let host = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || (!host.contains('.') && !host.starts_with("localhost") && !host.starts_with("127.") && !host.starts_with('[')) {
        return None;
    }
    Some(normalized)
}

fn is_url_body_char(ch: char) -> bool {
    !ch.is_whitespace()
        && !ch.is_control()
        && !matches!(ch, '<' | '>' | '"' | '`' | '{' | '}' | '|' | '\\' | '^')
        && ch.is_ascii()
}

fn trim_trailing_url_punctuation(s: &str) -> &str {
    let mut end = s.len();
    while end > 0 {
        let slice = &s[..end];
        let Some(last) = slice.chars().next_back() else {
            break;
        };
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' => true,
            ')' => {
                let opens = slice.chars().filter(|&c| c == '(').count();
                let closes = slice.chars().filter(|&c| c == ')').count();
                closes > opens
            }
            ']' => {
                let opens = slice.chars().filter(|&c| c == '[').count();
                let closes = slice.chars().filter(|&c| c == ']').count();
                closes > opens
            }
            _ => false,
        };
        if strip {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    &s[..end]
}

/// Extracts the first valid `http(s)://` URL from arbitrary selected text.
pub fn extract_first_url_from_text(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`'));
        for prefix in ["https://", "http://", "www."] {
            if let Some(idx) = cleaned.find(prefix) {
                let candidate: String = cleaned[idx..]
                    .chars()
                    .take_while(|&c| is_url_body_char(c))
                    .collect();
                let trimmed = trim_trailing_url_punctuation(&candidate);
                if let Some(valid) = validate_http_url(trimmed) {
                    return Some(valid);
                }
            }
        }
    }
    None
}

/// Scans all visible terminal rows (stitching soft-wrapped lines that reach the rightmost column)
/// and returns all clickable HTTP/HTTPS URLs with their exact `(col, row)` spans.
pub fn detect_urls_in_screen(rows_data: &[Vec<TerminalCell>]) -> Vec<DetectedUrl> {
    let mut results = Vec::new();
    if rows_data.is_empty() {
        return results;
    }

    let mut row_idx = 0;
    while row_idx < rows_data.len() {
        // Stitch consecutive rows when a row is full up to its last non-spacer column with URL chars.
        let mut combined_chars: Vec<(char, usize, usize, usize)> = Vec::new(); // (ch, row, start_col, end_col)
        let mut r = row_idx;
        loop {
            let row = &rows_data[r];
            let mut last_non_space_end_col = None;
            for (c, cell) in row.iter().enumerate() {
                if cell.flags.wide_spacer {
                    continue;
                }
                let ch = if cell.ch == '\0' { ' ' } else { cell.ch };
                let end_col = if cell.flags.wide {
                    (c + 1).min(row.len().saturating_sub(1))
                } else {
                    c
                };
                if ch != ' ' {
                    last_non_space_end_col = Some((ch, end_col));
                }
                combined_chars.push((ch, r, c, end_col));
            }
            let row_plain: String = row
                .iter()
                .filter(|cell| !cell.flags.wide_spacer)
                .map(|cell| if cell.ch == '\0' { ' ' } else { cell.ch })
                .collect();
            let last_token = row_plain.rsplit(' ').next().unwrap_or("");
            let token_is_open_url = (last_token.contains("https://")
                || last_token.contains("http://")
                || last_token.starts_with("www.")
                || r > row_idx)
                && !last_token.ends_with(").")
                && !last_token.ends_with("].")
                && !matches!(
                    last_non_space_end_col.map(|(ch, _)| ch),
                    Some('.' | ',' | ';' | ')' | ']' | '\'' | '"')
                );

            let wraps_to_next = r + 1 < rows_data.len()
                && !row.is_empty()
                && token_is_open_url
                && last_non_space_end_col
                    .is_some_and(|(ch, end_col)| end_col + 1 == row.len() && is_url_body_char(ch))
                && rows_data[r + 1]
                    .first()
                    .is_some_and(|first| first.ch != '\0' && is_url_body_char(first.ch));
            if wraps_to_next {
                r += 1;
            } else {
                break;
            }
        }

        // Build plain string with byte-offset -> cell mapping.
        let mut line_str = String::with_capacity(combined_chars.len());
        let mut byte_to_cell: Vec<(usize, usize, usize)> = Vec::with_capacity(combined_chars.len());
        for &(ch, cell_row, start_col, end_col) in &combined_chars {
            let start_b = line_str.len();
            line_str.push(ch);
            while byte_to_cell.len() < line_str.len() {
                byte_to_cell.push((cell_row, start_col, end_col));
            }
            let _ = start_b;
        }

        let mut search_from = 0;
        while search_from < line_str.len() {
            let rest = &line_str[search_from..];
            let next_match = ["https://", "http://", "www."]
                .into_iter()
                .filter_map(|pat| rest.find(pat).map(|pos| (pos, pat)))
                .min_by_key(|(pos, _)| *pos);

            let Some((rel_pos, pat)) = next_match else {
                break;
            };
            let match_start = search_from + rel_pos;
            // Avoid matching `www.` inside another word like `mywww.foo.com`
            if pat == "www." && match_start > 0 {
                let prev = line_str[..match_start].chars().next_back().unwrap_or(' ');
                if prev.is_ascii_alphanumeric() || prev == '/' || prev == '.' {
                    search_from = match_start + pat.len();
                    continue;
                }
            }

            let raw_span: String = line_str[match_start..]
                .chars()
                .take_while(|&c| is_url_body_char(c))
                .collect();
            let trimmed = trim_trailing_url_punctuation(&raw_span);
            if !trimmed.is_empty()
                && let Some(url) = validate_http_url(trimmed)
            {
                let match_end_exclusive = match_start + trimmed.len();
                let (sr, sc, _) = byte_to_cell[match_start];
                let (er, _, ec) = byte_to_cell[match_end_exclusive - 1];
                results.push(DetectedUrl {
                    start: (sc, sr),
                    end: (ec, er),
                    url,
                });
                search_from = match_end_exclusive;
            } else {
                search_from = match_start + pat.len();
            }
        }

        row_idx = r + 1;
    }

    results
}

pub fn find_url_at_cell(
    rows_data: &[Vec<TerminalCell>],
    col: usize,
    row: usize,
) -> Option<DetectedUrl> {
    detect_urls_in_screen(rows_data)
        .into_iter()
        .find(|u| u.contains(col, row))
}
