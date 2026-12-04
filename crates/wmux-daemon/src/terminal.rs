use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags as AlacrittyFlags;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};
use std::sync::{Arc, Mutex};
use wmux_protocol::model::{
    CellFlags, CursorSnapshot, DirtyRow, PaneId, Rgb, TerminalCell, TerminalScreen,
    TerminalScreenDelta, TerminalSearchMatch,
};

const DEFAULT_FG: Rgb = Rgb::new(226, 232, 240);
const DEFAULT_BG: Rgb = Rgb::new(15, 18, 25);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalSignal {
    TitleChanged(String),
    CwdChanged(String),
    Notification { title: Option<String>, body: String },
    Bell,
    CommandStarted,
    CommandFinished { exit_code: Option<i32> },
    /// Response bytes that the terminal emulator must write back to the PTY (e.g. DSR/CPR `\x1b[1;1R`).
    PtyWrite(String),
}

#[derive(Clone, Default)]
struct EventCollector {
    events: Arc<Mutex<Vec<TermEvent>>>,
}

impl EventCollector {
    fn drain(&self) -> Vec<TermEvent> {
        let mut guard = self.events.lock().unwrap();
        std::mem::take(&mut *guard)
    }
}

impl EventListener for EventCollector {
    fn send_event(&self, event: TermEvent) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(event);
        }
    }
}

struct TermSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscState {
    Ground,
    Escape,
    InOsc,
    OscEscape,
}

/// Streaming OSC + standalone BEL extractor that safely handles chunked PTY reads.
struct OscScanner {
    state: OscState,
    buf: Vec<u8>,
}

impl OscScanner {
    fn new() -> Self {
        Self {
            state: OscState::Ground,
            buf: Vec::new(),
        }
    }

    fn scan(&mut self, bytes: &[u8], signals: &mut Vec<TerminalSignal>) {
        const MAX_OSC_LEN: usize = 8192;
        for &b in bytes {
            match self.state {
                OscState::Ground => match b {
                    0x1b => self.state = OscState::Escape,
                    0x07 => signals.push(TerminalSignal::Bell),
                    _ => {}
                },
                OscState::Escape => match b {
                    b']' => {
                        self.buf.clear();
                        self.state = OscState::InOsc;
                    }
                    0x1b => self.state = OscState::Escape,
                    _ => self.state = OscState::Ground,
                },
                OscState::InOsc => match b {
                    0x07 => {
                        self.finish_osc(signals);
                        self.state = OscState::Ground;
                    }
                    0x1b => self.state = OscState::OscEscape,
                    _ => {
                        if self.buf.len() < MAX_OSC_LEN {
                            self.buf.push(b);
                        }
                    }
                },
                OscState::OscEscape => match b {
                    b'\\' => {
                        self.finish_osc(signals);
                        self.state = OscState::Ground;
                    }
                    0x1b => {
                        self.buf.clear();
                        self.state = OscState::Escape;
                    }
                    _ => {
                        self.buf.clear();
                        self.state = OscState::Ground;
                    }
                },
            }
        }
    }

    fn finish_osc(&mut self, signals: &mut Vec<TerminalSignal>) {
        let Ok(raw) = std::str::from_utf8(&self.buf) else {
            self.buf.clear();
            return;
        };
        if let Some((code, rest)) = raw.split_once(';') {
            match code {
                "7" => {
                    if let Some(path) = parse_osc7_path(rest) {
                        signals.push(TerminalSignal::CwdChanged(path));
                    }
                }
                "9" => {
                    if let Some(raw_cwd) = rest.strip_prefix("9;") {
                        let cleaned = raw_cwd.trim().trim_matches('"').trim();
                        if !cleaned.is_empty() {
                            signals.push(TerminalSignal::CwdChanged(cleaned.to_string()));
                        }
                    } else if !rest.starts_with("4;") && !rest.is_empty() {
                        // Ignore ConEmu progress sequences `9;4;...` as plain toast notifications.
                        signals.push(TerminalSignal::Notification {
                            title: None,
                            body: rest.to_string(),
                        });
                    }
                }
                "99" => {
                    // Kitty notification protocol: `99;metadata;payload`
                    let body = rest.split_once(';').map(|(_, p)| p).unwrap_or(rest);
                    if !body.is_empty() {
                        signals.push(TerminalSignal::Notification {
                            title: None,
                            body: body.to_string(),
                        });
                    }
                }
                "777" => {
                    // rxvt/Ghostty/iTerm2 notify: `777;notify;title;body`
                    if let Some(after_notify) = rest.strip_prefix("notify;") {
                        let (title, body) = after_notify
                            .split_once(';')
                            .map(|(t, b)| (Some(t.to_string()), b.to_string()))
                            .unwrap_or((None, after_notify.to_string()));
                        if !body.is_empty() || title.as_ref().is_some_and(|t| !t.is_empty()) {
                            signals.push(TerminalSignal::Notification { title, body });
                        }
                    }
                }
                "133" => {
                    let mut parts = rest.split(';');
                    match parts.next() {
                        Some("C") => signals.push(TerminalSignal::CommandStarted),
                        Some("D") => {
                            let exit_code = parts.next().and_then(|s| s.parse::<i32>().ok());
                            signals.push(TerminalSignal::CommandFinished { exit_code });
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        self.buf.clear();
    }
}

fn parse_osc7_path(uri: &str) -> Option<String> {
    let stripped = uri.strip_prefix("file://")?;
    let idx = stripped.find('/')?;
    let path_part = &stripped[idx..];
    let decoded = percent_decode(path_part);
    // Strip leading slash before Windows drive letter: `/E:/foo` -> `E:/foo`
    let normalized = if decoded.len() >= 3
        && decoded.starts_with('/')
        && decoded.as_bytes()[1].is_ascii_alphabetic()
        && decoded.as_bytes()[2] == b':'
    {
        decoded[1..].replace('/', "\\")
    } else if cfg!(windows) && decoded.contains(':') {
        decoded.replace('/', "\\")
    } else {
        decoded
    };
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[derive(Clone, PartialEq, Eq)]
struct LastSentMeta {
    cols: u16,
    rows: u16,
    display_offset: usize,
    history_size: usize,
    cursor: CursorSnapshot,
    title: String,
    bracketed_paste: bool,
}

pub struct TerminalEngine {
    pane_id: PaneId,
    cols: u16,
    rows: u16,
    term: Term<EventCollector>,
    processor: Processor,
    events: EventCollector,
    osc_scanner: OscScanner,
    title: String,
    cwd: Option<String>,
    seq: u64,
    last_row_hashes: Vec<u64>,
    last_sent_meta: Option<LastSentMeta>,
}

impl TerminalEngine {
    pub fn new(pane_id: PaneId, cols: u16, rows: u16) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let events = EventCollector::default();
        let config = TermConfig {
            scrolling_history: 10_000,
            ..TermConfig::default()
        };
        let size = TermSize {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(config, &size, events.clone());
        Self {
            pane_id,
            cols,
            rows,
            term,
            processor: Processor::new(),
            events,
            osc_scanner: OscScanner::new(),
            title: String::new(),
            cwd: None,
            seq: 0,
            last_row_hashes: Vec::new(),
            last_sent_meta: None,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<TerminalSignal> {
        let mut signals = Vec::new();
        self.osc_scanner.scan(bytes, &mut signals);
        self.processor.advance(&mut self.term, bytes);

        let mut had_osc_cwd = false;
        for signal in &signals {
            if let TerminalSignal::CwdChanged(path) = signal {
                self.cwd = Some(path.clone());
                had_osc_cwd = true;
            }
        }

        if !had_osc_cwd
            && let Some(prompt_cwd) = self.detect_prompt_cwd()
            && self.cwd.as_deref() != Some(prompt_cwd.as_str())
        {
            self.cwd = Some(prompt_cwd.clone());
            signals.push(TerminalSignal::CwdChanged(prompt_cwd));
        }

        for ev in self.events.drain() {
            match ev {
                TermEvent::Title(title) => {
                    self.title = title.clone();
                    signals.push(TerminalSignal::TitleChanged(title));
                }
                TermEvent::ResetTitle => {
                    self.title.clear();
                    signals.push(TerminalSignal::TitleChanged(String::new()));
                }
                TermEvent::PtyWrite(reply) => {
                    signals.push(TerminalSignal::PtyWrite(reply));
                }
                _ => {}
            }
        }

        signals
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(TermSize {
            cols: cols as usize,
            rows: rows as usize,
        });
    }

    pub fn scroll(&mut self, delta_lines: i32) {
        self.term.scroll_display(Scroll::Delta(delta_lines));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    pub fn set_display_offset(&mut self, target_offset: usize) {
        let clamped = target_offset.min(self.term.grid().history_size());
        let current = self.term.grid().display_offset();
        let delta = clamped as i32 - current as i32;
        if delta != 0 {
            self.term.scroll_display(Scroll::Delta(delta));
        }
    }

    pub fn search(
        &self,
        query: &str,
        case_sensitive: bool,
        use_regex: bool,
        max_matches: usize,
    ) -> Result<(Vec<TerminalSearchMatch>, bool), String> {
        if query.is_empty() || max_matches == 0 {
            return Ok((Vec::new(), false));
        }
        let pattern = if use_regex {
            query.to_string()
        } else {
            regex::escape(query)
        };
        let re = regex::RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .size_limit(1 << 20)
            .build()
            .map_err(|e| e.to_string())?;

        let grid = self.term.grid();
        let cols = grid.columns();
        let screen_lines = grid.screen_lines() as i32;
        let history = grid.history_size() as i32;

        let mut matches = Vec::new();
        let mut truncated = false;
        let mut line_str = String::with_capacity(cols);
        let mut spans: Vec<(usize, usize, u16, u16)> = Vec::with_capacity(cols);

        // Scan newest-first (live screen bottom -> older scrollback) so `max_matches` always
        // preserves the most recent visible hits, then reverse into chronological order.
        'lines: for l in ((-history)..screen_lines).rev() {
            line_str.clear();
            spans.clear();
            for c in 0..cols {
                let cell = &grid[Point::new(Line(l), Column(c))];
                if cell.flags.contains(AlacrittyFlags::WIDE_CHAR_SPACER) {
                    continue;
                }
                let ch = if cell.c == '\0' { ' ' } else { cell.c };
                let b_start = line_str.len();
                line_str.push(ch);
                let b_end = line_str.len();
                let w = if cell.flags.contains(AlacrittyFlags::WIDE_CHAR) {
                    2u16
                } else {
                    1u16
                };
                spans.push((b_start, b_end, c as u16, (c as u16 + w).min(cols as u16)));
            }

            let trimmed = line_str.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            let mut row_hits = Vec::new();
            for m in re.find_iter(trimmed) {
                if m.start() >= m.end() {
                    continue;
                }
                let Some(first_span) = spans.iter().find(|s| s.1 > m.start()) else {
                    continue;
                };
                let Some(last_span) = spans.iter().rev().find(|s| s.0 < m.end()) else {
                    continue;
                };
                row_hits.push(TerminalSearchMatch {
                    grid_line: l,
                    start_col: first_span.2,
                    end_col: last_span.3,
                });
            }
            for hit in row_hits.into_iter().rev() {
                matches.push(hit);
                if matches.len() >= max_matches {
                    truncated = true;
                    break 'lines;
                }
            }
        }

        matches.reverse();
        Ok((matches, truncated))
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    pub fn set_initial_cwd(&mut self, cwd: Option<String>) {
        if self.cwd.is_none() {
            self.cwd = cwd;
        }
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn snapshot_screen(&self) -> TerminalScreen {
        let grid = self.term.grid();
        let cols = grid.columns();
        let rows = grid.screen_lines();
        let display_offset = grid.display_offset();
        let history_size = grid.history_size();

        let mut rows_data = Vec::with_capacity(rows);
        for screen_row in 0..rows {
            let line = Line(screen_row as i32 - display_offset as i32);
            let mut row_cells = Vec::with_capacity(cols);
            for col in 0..cols {
                let cell = &grid[Point::new(line, Column(col))];
                let flags = cell.flags;
                let inverse = flags.contains(AlacrittyFlags::INVERSE);
                let mut fg = resolve_color(cell.fg);
                let mut bg = resolve_color(cell.bg);
                if inverse {
                    std::mem::swap(&mut fg, &mut bg);
                }
                row_cells.push(TerminalCell {
                    ch: cell.c,
                    fg,
                    bg,
                    flags: CellFlags {
                        bold: flags.contains(AlacrittyFlags::BOLD),
                        italic: flags.contains(AlacrittyFlags::ITALIC),
                        underline: flags.contains(AlacrittyFlags::UNDERLINE),
                        inverse,
                        dim: flags.contains(AlacrittyFlags::DIM),
                        wide: flags.contains(AlacrittyFlags::WIDE_CHAR),
                        wide_spacer: flags.contains(AlacrittyFlags::WIDE_CHAR_SPACER),
                    },
                });
            }
            rows_data.push(row_cells);
        }

        let cursor_point = grid.cursor.point;
        let visible_cursor_row = cursor_point.line.0 + display_offset as i32;
        let cursor_visible = self.term.mode().contains(TermMode::SHOW_CURSOR)
            && visible_cursor_row >= 0
            && (visible_cursor_row as usize) < rows;

        TerminalScreen {
            pane_id: self.pane_id,
            seq: self.seq,
            cols: cols as u16,
            rows: rows as u16,
            display_offset,
            history_size,
            cursor: CursorSnapshot {
                col: cursor_point.column.0 as u16,
                row: visible_cursor_row.max(0) as u16,
                visible: cursor_visible,
            },
            rows_data,
            title: self.title.clone(),
            bracketed_paste: self.term.mode().contains(TermMode::BRACKETED_PASTE),
        }
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Captures a full `TerminalScreen`. Initializes the delta baseline only when no delta
    /// sequence has been emitted yet (`seq == 0`), avoiding clobbering in-flight coalesced diffs
    /// for existing subscribers.
    pub fn snapshot_screen_and_sync(&mut self) -> TerminalScreen {
        if self.seq == 0 {
            self.seq = 1;
            let screen = self.snapshot_screen();
            self.last_row_hashes = screen.rows_data.iter().map(|r| hash_row(r)).collect();
            self.last_sent_meta = Some(LastSentMeta {
                cols: screen.cols,
                rows: screen.rows,
                display_offset: screen.display_offset,
                history_size: screen.history_size,
                cursor: screen.cursor,
                title: screen.title.clone(),
                bracketed_paste: screen.bracketed_paste,
            });
            return screen;
        }
        self.snapshot_screen()
    }

    /// Computes a dirty-row `TerminalScreenDelta` since the last emitted delta or synced snapshot.
    /// Returns `None` when neither visible cells nor metadata changed (unless `force_full` is set).
    pub fn take_screen_delta(&mut self, force_full: bool) -> Option<TerminalScreenDelta> {
        let screen = self.snapshot_screen();
        let row_hashes: Vec<u64> = screen.rows_data.iter().map(|r| hash_row(r)).collect();
        let meta = LastSentMeta {
            cols: screen.cols,
            rows: screen.rows,
            display_offset: screen.display_offset,
            history_size: screen.history_size,
            cursor: screen.cursor,
            title: screen.title.clone(),
            bracketed_paste: screen.bracketed_paste,
        };

        let need_full = force_full
            || self
                .last_sent_meta
                .as_ref()
                .is_none_or(|prev| prev.cols != meta.cols || prev.rows != meta.rows)
            || self.last_row_hashes.len() != row_hashes.len();

        if need_full {
            self.seq = self.seq.wrapping_add(1);
            let dirty_rows = screen
                .rows_data
                .into_iter()
                .enumerate()
                .map(|(idx, cells)| DirtyRow {
                    row: idx as u16,
                    cells,
                })
                .collect();
            self.last_row_hashes = row_hashes;
            self.last_sent_meta = Some(meta);
            return Some(TerminalScreenDelta {
                pane_id: self.pane_id,
                seq: self.seq,
                full: true,
                cols: screen.cols,
                rows: screen.rows,
                display_offset: screen.display_offset,
                history_size: screen.history_size,
                cursor: screen.cursor,
                title: screen.title,
                bracketed_paste: screen.bracketed_paste,
                dirty_rows,
            });
        }

        let mut dirty_rows = Vec::new();
        for (idx, (cells, &h)) in screen.rows_data.into_iter().zip(row_hashes.iter()).enumerate() {
            if self.last_row_hashes[idx] != h {
                dirty_rows.push(DirtyRow {
                    row: idx as u16,
                    cells,
                });
            }
        }

        if dirty_rows.is_empty() && self.last_sent_meta.as_ref() == Some(&meta) {
            return None;
        }

        self.seq = self.seq.wrapping_add(1);
        self.last_row_hashes = row_hashes;
        self.last_sent_meta = Some(meta);
        Some(TerminalScreenDelta {
            pane_id: self.pane_id,
            seq: self.seq,
            full: false,
            cols: screen.cols,
            rows: screen.rows,
            display_offset: screen.display_offset,
            history_size: screen.history_size,
            cursor: screen.cursor,
            title: screen.title,
            bracketed_paste: screen.bracketed_paste,
            dirty_rows,
        })
    }

    pub fn capture_text(&self, max_lines: Option<usize>) -> String {
        let grid = self.term.grid();
        let cols = grid.columns();
        let screen_lines = grid.screen_lines() as i32;
        let history = grid.history_size() as i32;

        let mut lines = Vec::with_capacity((screen_lines + history) as usize);
        for l in (-history)..screen_lines {
            let mut line_str = String::new();
            for c in 0..cols {
                let cell = &grid[Point::new(Line(l), Column(c))];
                if cell.flags.contains(AlacrittyFlags::WIDE_CHAR_SPACER) {
                    continue;
                }
                line_str.push(cell.c);
            }
            lines.push(line_str.trim_end().to_string());
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        if let Some(limit) = max_lines
            && lines.len() > limit
        {
            let start = lines.len() - limit;
            lines.drain(..start);
        }
        lines.join("\n")
    }

    fn detect_prompt_cwd(&self) -> Option<String> {
        let grid = self.term.grid();
        let cols = grid.columns();
        let cursor_line = grid.cursor.point.line;
        let mut line_str = String::with_capacity(cols);
        for c in 0..cols {
            let cell = &grid[Point::new(cursor_line, Column(c))];
            if cell.flags.contains(AlacrittyFlags::WIDE_CHAR_SPACER) {
                continue;
            }
            line_str.push(cell.c);
        }
        let candidate = extract_windows_prompt_cwd(&line_str)?;
        if std::path::Path::new(&candidate).is_dir() {
            Some(candidate)
        } else {
            None
        }
    }
}

/// Extracts a Windows directory path from standard PowerShell (`PS C:\path> ...`)
/// or CMD (`C:\path>...`) prompts.
pub fn extract_windows_prompt_cwd(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let without_ps = trimmed.strip_prefix("PS ").unwrap_or(trimmed);
    let gt_idx = without_ps.find('>')?;
    let candidate = without_ps[..gt_idx].trim();
    let bytes = candidate.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        Some(candidate.replace('/', "\\"))
    } else {
        None
    }
}

fn hash_row(cells: &[TerminalCell]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for c in cells {
        for &b in &(c.ch as u32).to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        for &b in &[
            c.fg.r,
            c.fg.g,
            c.fg.b,
            c.bg.r,
            c.bg.g,
            c.bg.b,
            c.flags.to_bits(),
        ] {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

fn resolve_color(color: Color) -> Rgb {
    match color {
        Color::Spec(rgb) => Rgb::new(rgb.r, rgb.g, rgb.b),
        Color::Indexed(idx) => indexed_color(idx),
        Color::Named(named) => named_color(named),
    }
}

fn named_color(named: NamedColor) -> Rgb {
    match named {
        NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
            DEFAULT_FG
        }
        NamedColor::Background => DEFAULT_BG,
        NamedColor::Black | NamedColor::DimBlack => Rgb::new(26, 29, 38),
        NamedColor::Red | NamedColor::DimRed => Rgb::new(247, 118, 142),
        NamedColor::Green | NamedColor::DimGreen => Rgb::new(158, 206, 106),
        NamedColor::Yellow | NamedColor::DimYellow => Rgb::new(224, 175, 104),
        NamedColor::Blue | NamedColor::DimBlue => Rgb::new(122, 162, 247),
        NamedColor::Magenta | NamedColor::DimMagenta => Rgb::new(187, 154, 247),
        NamedColor::Cyan | NamedColor::DimCyan => Rgb::new(125, 207, 255),
        NamedColor::White | NamedColor::DimWhite => Rgb::new(192, 202, 245),
        NamedColor::BrightBlack => Rgb::new(86, 95, 137),
        NamedColor::BrightRed => Rgb::new(255, 137, 157),
        NamedColor::BrightGreen => Rgb::new(175, 224, 128),
        NamedColor::BrightYellow => Rgb::new(240, 198, 116),
        NamedColor::BrightBlue => Rgb::new(145, 181, 255),
        NamedColor::BrightMagenta => Rgb::new(202, 174, 255),
        NamedColor::BrightCyan => Rgb::new(155, 224, 255),
        NamedColor::BrightWhite => Rgb::new(248, 250, 252),
        NamedColor::Cursor => Rgb::new(122, 162, 247),
    }
}

fn indexed_color(idx: u8) -> Rgb {
    match idx {
        0 => named_color(NamedColor::Black),
        1 => named_color(NamedColor::Red),
        2 => named_color(NamedColor::Green),
        3 => named_color(NamedColor::Yellow),
        4 => named_color(NamedColor::Blue),
        5 => named_color(NamedColor::Magenta),
        6 => named_color(NamedColor::Cyan),
        7 => named_color(NamedColor::White),
        8 => named_color(NamedColor::BrightBlack),
        9 => named_color(NamedColor::BrightRed),
        10 => named_color(NamedColor::BrightGreen),
        11 => named_color(NamedColor::BrightYellow),
        12 => named_color(NamedColor::BrightBlue),
        13 => named_color(NamedColor::BrightMagenta),
        14 => named_color(NamedColor::BrightCyan),
        15 => named_color(NamedColor::BrightWhite),
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let to_u8 = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Rgb::new(to_u8(r), to_u8(g), to_u8(b))
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            Rgb::new(v, v, v)
        }
    }
}
