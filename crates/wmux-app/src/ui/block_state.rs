use crate::ui::ai_session::InlineTurnAnchor;
use crate::ui::warp_input::WarpInputState;
use gpui::ScrollHandle;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Index;
use std::rc::Rc;
use wmux_protocol::model::{
    BlockId, BlockLine, BlockState, CommandBlock, CommandBlockSummary, PaneViewMode,
    ProcessTelemetry,
};

pub const DEFAULT_MAX_LINES_PER_PANE: usize = 10_000;
pub const MAX_FILTERED_RENDER_LINES: usize = 400;
pub const MAX_EXPANDED_RENDER_LINES: usize = 800;

/// Character position `(line, col)` inside a completed `CommandBlock`'s `lines`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BlockTextPos {
    pub line: usize,
    pub col: usize,
}

impl BlockTextPos {
    pub const fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockTextSelection {
    pub block_id: BlockId,
    pub start: BlockTextPos,
    pub end: BlockTextPos,
}

impl BlockTextSelection {
    pub fn normalized(&self) -> (BlockTextPos, BlockTextPos) {
        if self.start <= self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn line_char_range(
        &self,
        block_id: BlockId,
        line_idx: usize,
        line_char_len: usize,
    ) -> Option<(usize, usize)> {
        if self.block_id != block_id || self.is_empty() {
            return None;
        }
        let (start, end) = self.normalized();
        if line_idx < start.line || line_idx > end.line {
            return None;
        }
        let from = if line_idx == start.line {
            start.col.min(line_char_len)
        } else {
            0
        };
        let to = if line_idx == end.line {
            end.col.min(line_char_len)
        } else {
            line_char_len
        };
        (to > from).then_some((from, to))
    }

    pub fn extract_text(&self, block: &CommandBlock) -> Option<String> {
        if self.block_id != block.summary.id || self.is_empty() {
            return None;
        }
        let (start, end) = self.normalized();
        if start.line >= block.lines.len() {
            return None;
        }
        let end_line = end.line.min(block.lines.len().saturating_sub(1));
        let mut out = String::new();
        for (offset, line) in block.lines[start.line..=end_line].iter().enumerate() {
            let line_idx = start.line + offset;
            if offset > 0 {
                out.push('\n');
            }
            let plain = line.plain_text();
            let chars: Vec<char> = plain.chars().collect();
            let from = if line_idx == start.line {
                start.col.min(chars.len())
            } else {
                0
            };
            let to = if line_idx == end.line {
                end.col.min(chars.len())
            } else {
                chars.len()
            };
            if to > from {
                for ch in &chars[from..to] {
                    out.push(*ch);
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }
}

#[derive(Debug, Clone)]
pub struct BlockLineGeometry {
    pub origin_x: f32,
    /// Cumulative x-offset (in px relative to `origin_x`) for each char boundary `0..=char_len`.
    pub char_x: Vec<f32>,
}

impl BlockLineGeometry {
    pub fn hit_test_char(&self, mouse_x: f32) -> usize {
        if self.char_x.len() <= 1 {
            return 0;
        }
        let rel = mouse_x - self.origin_x;
        if rel <= 0.0 {
            return 0;
        }
        let last_idx = self.char_x.len() - 1;
        for i in 0..last_idx {
            let mid = (self.char_x[i] + self.char_x[i + 1]) * 0.5;
            if rel < mid {
                return i;
            }
        }
        last_idx
    }
}

pub fn word_bounds_in_str(line: &str, char_col: usize) -> (usize, usize) {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let idx = char_col.min(chars.len().saturating_sub(1));
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '/';
    let target_word = is_word(chars[idx]);
    let mut start = idx;
    while start > 0 && is_word(chars[start - 1]) == target_word {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && is_word(chars[end]) == target_word {
        end += 1;
    }
    (start, end)
}

/// `VecDeque`-backed completed block ring that supports O(1) front eviction while
/// maintaining a contiguous slice for read-only consumers (e.g. AI tool formatting).
#[derive(Debug, Default)]
pub struct BlockQueue {
    inner: VecDeque<CommandBlock>,
}

impl BlockQueue {
    pub fn new() -> Self {
        Self {
            inner: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&CommandBlock> {
        self.inner.get(index)
    }

    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, CommandBlock> {
        self.inner.iter()
    }

    pub fn iter_mut(&mut self) -> std::collections::vec_deque::IterMut<'_, CommandBlock> {
        self.inner.iter_mut()
    }

    pub fn as_slice(&self) -> &[CommandBlock] {
        let (front, back) = self.inner.as_slices();
        debug_assert!(
            back.is_empty(),
            "BlockQueue invariant violated: second slice non-empty"
        );
        front
    }

    pub fn push_back(&mut self, block: CommandBlock) {
        self.inner.push_back(block);
        self.ensure_contiguous();
    }

    pub fn pop_front(&mut self) -> Option<CommandBlock> {
        // Popping from the front of a contiguous VecDeque preserves contiguity in O(1).
        self.inner.pop_front()
    }

    pub fn retain<F>(&mut self, f: F)
    where
        F: FnMut(&CommandBlock) -> bool,
    {
        self.inner.retain(f);
        self.ensure_contiguous();
    }

    pub fn replace_all(&mut self, blocks: Vec<CommandBlock>) {
        self.inner = VecDeque::from(blocks);
    }

    fn ensure_contiguous(&mut self) {
        if !self.inner.as_slices().1.is_empty() {
            self.inner.make_contiguous();
        }
    }
}

impl Index<usize> for BlockQueue {
    type Output = CommandBlock;
    fn index(&self, index: usize) -> &Self::Output {
        &self.inner[index]
    }
}

impl<'a> IntoIterator for &'a BlockQueue {
    type Item = &'a CommandBlock;
    type IntoIter = std::collections::vec_deque::Iter<'a, CommandBlock>;
    fn into_iter(self) -> Self::IntoIter {
        self.inner.iter()
    }
}

#[derive(Debug, Clone)]
pub struct CachedBlockFilter {
    pub query_lower: String,
    pub errors_only: bool,
    pub block_line_count: usize,
    pub matched_indices: Vec<usize>,
}

/// Canonical per-block line-filter predicate shared by height estimation, caching, and rendering.
/// `query_lower` must already be trimmed and ASCII-lowercased.
pub fn line_matches_filter(line: &BlockLine, query_lower: &str, errors_only: bool) -> bool {
    if query_lower.is_empty() && !errors_only {
        return true;
    }
    let txt = line.plain_text();
    let ok_q = query_lower.is_empty() || txt.to_ascii_lowercase().contains(query_lower);
    let ok_e = !errors_only || is_error_like_line(&txt);
    ok_q && ok_e
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimelineKey {
    Terminal(BlockId),
    AgentTurn(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineEntry {
    Terminal { block_idx: usize, block_id: BlockId },
    AgentTurn { turn_idx: usize, turn_id: u64 },
}

impl TimelineEntry {
    pub fn key(self) -> TimelineKey {
        match self {
            Self::Terminal { block_id, .. } => TimelineKey::Terminal(block_id),
            Self::AgentTurn { turn_id, .. } => TimelineKey::AgentTurn(turn_id),
        }
    }
}

/// Deterministically merges completed `CommandBlock`s with inline `InlineTurnAnchor`s into a
/// single chronological timeline.
///
/// - Turns with `after_terminal_block == None` appear before any terminal block.
/// - Turns anchored to an evicted `BlockId` (smaller than the next surviving block) are placed
///   right before the first surviving block with a larger `BlockId`.
/// - Multiple turns anchored to the same `BlockId` preserve their `turn_id` creation order.
pub fn build_merged_timeline(
    blocks: &BlockQueue,
    turns: &[InlineTurnAnchor],
) -> Vec<TimelineEntry> {
    if turns.is_empty() {
        return blocks
            .iter()
            .enumerate()
            .map(|(block_idx, b)| TimelineEntry::Terminal {
                block_idx,
                block_id: b.summary.id,
            })
            .collect();
    }

    let mut out = Vec::with_capacity(blocks.len() + turns.len());
    let mut t_idx = 0usize;

    // 1. Emit turns that occurred before any terminal block existed.
    while t_idx < turns.len() && turns[t_idx].after_terminal_block.is_none() {
        out.push(TimelineEntry::AgentTurn {
            turn_idx: t_idx,
            turn_id: turns[t_idx].turn_id,
        });
        t_idx += 1;
    }

    // 2. Interleave terminal blocks and anchored agent turns.
    for (block_idx, block) in blocks.iter().enumerate() {
        let bid = block.summary.id;
        // Flush turns anchored to blocks older than `bid` (e.g. evicted blocks).
        while t_idx < turns.len()
            && turns[t_idx]
                .after_terminal_block
                .is_some_and(|anchor| anchor < bid)
        {
            out.push(TimelineEntry::AgentTurn {
                turn_idx: t_idx,
                turn_id: turns[t_idx].turn_id,
            });
            t_idx += 1;
        }
        out.push(TimelineEntry::Terminal {
            block_idx,
            block_id: bid,
        });
        // Flush turns anchored directly after `bid`.
        while t_idx < turns.len()
            && turns[t_idx].after_terminal_block == Some(bid)
        {
            out.push(TimelineEntry::AgentTurn {
                turn_idx: t_idx,
                turn_id: turns[t_idx].turn_id,
            });
            t_idx += 1;
        }
    }

    // 3. Emit any remaining turns (e.g. anchored to a block newer than current completed blocks).
    while t_idx < turns.len() {
        out.push(TimelineEntry::AgentTurn {
            turn_idx: t_idx,
            turn_id: turns[t_idx].turn_id,
        });
        t_idx += 1;
    }

    out
}

pub struct PaneBlockUiState {
    pub view_mode: PaneViewMode,
    pub blocks: BlockQueue,
    pub active_block: Option<CommandBlockSummary>,
    pub selected_block: Option<BlockId>,
    pub pending_scroll_to_block: Cell<Option<BlockId>>,
    pub collapsed: HashSet<BlockId>,
    pub expanded_long: HashSet<BlockId>,
    pub filter_open: Option<BlockId>,
    pub filter_queries: HashMap<BlockId, String>,
    pub errors_only: HashSet<BlockId>,
    pub filter_cache: RefCell<HashMap<BlockId, CachedBlockFilter>>,
    pub measured_heights: Rc<RefCell<HashMap<BlockId, f32>>>,
    /// Measured heights and collapse/selection state for inline AI turns in this pane's timeline.
    pub measured_agent_heights: Rc<RefCell<HashMap<u64, f32>>>,
    pub collapsed_agent_turns: HashSet<u64>,
    pub selected_agent_turn: Option<u64>,
    pub pending_scroll_to_agent_turn: Cell<Option<u64>>,
    pub last_layout_width: Cell<f32>,
    pub last_layout_line_h: Cell<f32>,
    pub running_fullscreen: bool,
    pub scroll_handle: ScrollHandle,
    pub pinned_to_bottom: bool,
    pub fetched_initial: bool,
    pub text_selection: Option<BlockTextSelection>,
    pub selecting_block: Option<BlockId>,
    pub line_geometries: Rc<RefCell<HashMap<(BlockId, usize), BlockLineGeometry>>>,
    pub warp_input: WarpInputState,
}

impl PaneBlockUiState {
    pub fn new(default_mode: PaneViewMode) -> Self {
        Self {
            view_mode: default_mode,
            blocks: BlockQueue::new(),
            active_block: None,
            selected_block: None,
            pending_scroll_to_block: Cell::new(None),
            collapsed: HashSet::new(),
            expanded_long: HashSet::new(),
            filter_open: None,
            filter_queries: HashMap::new(),
            errors_only: HashSet::new(),
            filter_cache: RefCell::new(HashMap::new()),
            measured_heights: Rc::new(RefCell::new(HashMap::new())),
            measured_agent_heights: Rc::new(RefCell::new(HashMap::new())),
            collapsed_agent_turns: HashSet::new(),
            selected_agent_turn: None,
            pending_scroll_to_agent_turn: Cell::new(None),
            last_layout_width: Cell::new(0.0),
            last_layout_line_h: Cell::new(0.0),
            running_fullscreen: false,
            scroll_handle: ScrollHandle::new(),
            pinned_to_bottom: true,
            fetched_initial: false,
            text_selection: None,
            selecting_block: None,
            line_geometries: Rc::new(RefCell::new(HashMap::new())),
            warp_input: WarpInputState::new(),
        }
    }

    pub fn extract_selected_block_text(&self) -> Option<(BlockId, String)> {
        let sel = self.text_selection?;
        let block = self.find_block(sel.block_id)?;
        let text = sel.extract_text(block)?;
        Some((sel.block_id, text))
    }

    pub fn clear_text_selection(&mut self) {
        self.text_selection = None;
        self.selecting_block = None;
    }

    pub fn invalidate_block_layout(&self, block_id: BlockId) {
        self.measured_heights.borrow_mut().remove(&block_id);
        self.filter_cache.borrow_mut().remove(&block_id);
    }

    pub fn invalidate_agent_turn_layout(&self, turn_id: u64) {
        self.measured_agent_heights.borrow_mut().remove(&turn_id);
    }

    pub fn toggle_collapse_agent_turn(&mut self, turn_id: u64) {
        if !self.collapsed_agent_turns.remove(&turn_id) {
            self.collapsed_agent_turns.insert(turn_id);
        }
        self.invalidate_agent_turn_layout(turn_id);
    }

    pub fn sync_layout_metrics(&self, width: f32, line_h: f32) {
        let prev_w = self.last_layout_width.get();
        let prev_lh = self.last_layout_line_h.get();
        if (width - prev_w).abs() > 0.5 || (line_h - prev_lh).abs() > 0.25 {
            self.last_layout_width.set(width);
            self.last_layout_line_h.set(line_h);
            self.measured_heights.borrow_mut().clear();
            self.measured_agent_heights.borrow_mut().clear();
        }
    }

    fn cleanup_removed_block(&mut self, block_id: BlockId) {
        self.collapsed.remove(&block_id);
        self.expanded_long.remove(&block_id);
        self.filter_queries.remove(&block_id);
        self.errors_only.remove(&block_id);
        self.filter_cache.borrow_mut().remove(&block_id);
        self.measured_heights.borrow_mut().remove(&block_id);
        self.line_geometries
            .borrow_mut()
            .retain(|(bid, _), _| *bid != block_id);
        if self.selected_block == Some(block_id) {
            self.selected_block = None;
        }
        if self.pending_scroll_to_block.get() == Some(block_id) {
            self.pending_scroll_to_block.set(None);
        }
        if self.filter_open == Some(block_id) {
            self.filter_open = None;
        }
        if self
            .text_selection
            .is_some_and(|s| s.block_id == block_id)
            || self.selecting_block == Some(block_id)
        {
            self.clear_text_selection();
        }
    }

    pub fn total_stored_lines(&self) -> usize {
        self.blocks.iter().map(|b| b.lines.len()).sum()
    }

    pub fn set_snapshot(
        &mut self,
        blocks: Vec<CommandBlock>,
        active_block: Option<CommandBlockSummary>,
    ) {
        self.blocks.replace_all(blocks);
        self.active_block = active_block;
        self.fetched_initial = true;
        self.warp_input
            .seed_history(self.blocks.iter().map(|b| b.summary.command.clone()));
        if self.active_block.is_none() {
            self.running_fullscreen = false;
        }

        let mut live_ids: HashSet<BlockId> =
            self.blocks.iter().map(|b| b.summary.id).collect();
        if let Some(active) = &self.active_block {
            live_ids.insert(active.id);
        }

        self.collapsed.retain(|id| live_ids.contains(id));
        self.expanded_long.retain(|id| live_ids.contains(id));
        self.filter_queries.retain(|id, _| live_ids.contains(id));
        self.errors_only.retain(|id| live_ids.contains(id));
        // Snapshot content may have changed, so invalidate cached filters/heights/geometries for removed or replaced blocks.
        self.filter_cache.borrow_mut().clear();
        self.measured_heights.borrow_mut().clear();
        self.line_geometries
            .borrow_mut()
            .retain(|(bid, _), _| live_ids.contains(bid));
        if self
            .selected_block
            .is_some_and(|id| !live_ids.contains(&id))
        {
            self.selected_block = None;
        }
        if self
            .pending_scroll_to_block
            .get()
            .is_some_and(|id| !live_ids.contains(&id))
        {
            self.pending_scroll_to_block.set(None);
        }
        if self
            .filter_open
            .is_some_and(|id| !live_ids.contains(&id))
        {
            self.filter_open = None;
        }
        if self
            .text_selection
            .is_some_and(|s| !live_ids.contains(&s.block_id))
            || self
                .selecting_block
                .is_some_and(|id| !live_ids.contains(&id))
        {
            self.clear_text_selection();
        }
    }

    pub fn upsert_block(&mut self, block: CommandBlock, max_blocks: usize) {
        self.upsert_block_with_limits(block, max_blocks, DEFAULT_MAX_LINES_PER_PANE);
    }

    pub fn upsert_block_with_limits(
        &mut self,
        block: CommandBlock,
        max_blocks: usize,
        max_lines: usize,
    ) {
        match block.summary.state {
            BlockState::Running => {
                self.active_block = Some(block.summary);
            }
            BlockState::Completed { .. } | BlockState::Cancelled => {
                let block_id = block.summary.id;
                let cmd_for_history = block.summary.command.clone();
                if self
                    .active_block
                    .as_ref()
                    .is_some_and(|a| a.id == block_id)
                {
                    self.active_block = None;
                    self.running_fullscreen = false;
                }
                if let Some(existing) = self
                    .blocks
                    .iter_mut()
                    .find(|b| b.summary.id == block_id)
                {
                    *existing = block;
                    self.invalidate_block_layout(block_id);
                    self.line_geometries
                        .borrow_mut()
                        .retain(|(bid, _), _| *bid != block_id);
                } else {
                    self.blocks.push_back(block);
                }
                self.warp_input.push_history(cmd_for_history);
                let max_blocks = max_blocks.max(1);
                let max_lines = max_lines.max(100);
                let mut total_lines = self.total_stored_lines();
                let mut evicted_ids = Vec::new();
                while self.blocks.len() > max_blocks
                    || (self.blocks.len() > 1 && total_lines > max_lines)
                {
                    if let Some(evicted) = self.blocks.pop_front() {
                        total_lines = total_lines.saturating_sub(evicted.lines.len());
                        evicted_ids.push(evicted.summary.id);
                    } else {
                        break;
                    }
                }
                for id in evicted_ids {
                    self.cleanup_removed_block(id);
                }
            }
        }
        if self.pinned_to_bottom {
            self.scroll_handle.scroll_to_bottom();
        }
    }

    pub fn delete_block(&mut self, block_id: BlockId) {
        self.blocks.retain(|b| b.summary.id != block_id);
        self.cleanup_removed_block(block_id);
    }

    pub fn update_telemetry(
        &mut self,
        block_id: BlockId,
        telemetry: Option<ProcessTelemetry>,
    ) {
        if let Some(active) = self.active_block.as_mut()
            && active.id == block_id
        {
            active.process = telemetry;
        }
    }

    pub fn toggle_collapsed(&mut self, block_id: BlockId) {
        if !self.collapsed.remove(&block_id) {
            self.collapsed.insert(block_id);
        }
        self.measured_heights.borrow_mut().remove(&block_id);
    }

    pub fn toggle_expanded_long(&mut self, block_id: BlockId) {
        if !self.expanded_long.remove(&block_id) {
            self.expanded_long.insert(block_id);
        }
        self.measured_heights.borrow_mut().remove(&block_id);
    }

    pub fn toggle_errors_only(&mut self, block_id: BlockId) {
        if !self.errors_only.remove(&block_id) {
            self.errors_only.insert(block_id);
            self.collapsed.remove(&block_id);
        }
        self.invalidate_block_layout(block_id);
    }

    pub fn toggle_filter_open(&mut self, block_id: BlockId) {
        let prev = self.filter_open;
        if prev == Some(block_id) {
            self.filter_open = None;
        } else {
            self.filter_open = Some(block_id);
            self.collapsed.remove(&block_id);
        }
        if let Some(old_id) = prev {
            self.measured_heights.borrow_mut().remove(&old_id);
        }
        self.measured_heights.borrow_mut().remove(&block_id);
    }

    pub fn push_filter_query(&mut self, block_id: BlockId, text: &str) {
        self.filter_queries
            .entry(block_id)
            .or_default()
            .push_str(text);
        self.invalidate_block_layout(block_id);
    }

    pub fn pop_filter_query(&mut self, block_id: BlockId) {
        if let Some(q) = self.filter_queries.get_mut(&block_id) {
            q.pop();
        }
        self.invalidate_block_layout(block_id);
    }

    pub fn clear_filter(&mut self, block_id: BlockId) {
        self.filter_queries.remove(&block_id);
        self.errors_only.remove(&block_id);
        if self.filter_open == Some(block_id) {
            self.filter_open = None;
        }
        self.invalidate_block_layout(block_id);
    }

    fn normalized_filter_for(&self, block_id: BlockId) -> Option<(String, bool)> {
        let query_lower = self
            .filter_queries
            .get(&block_id)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let errs_only = self.errors_only.contains(&block_id);
        if query_lower.is_empty() && !errs_only {
            None
        } else {
            Some((query_lower, errs_only))
        }
    }

    /// Runs `f` with the cached matched line indices for `block` when a filter is active.
    /// Returns `None` if no filter is active on `block`.
    pub fn with_filtered_indices<R>(
        &self,
        block: &CommandBlock,
        f: impl FnOnce(&[usize]) -> R,
    ) -> Option<R> {
        let id = block.summary.id;
        let (query_lower, errors_only) = self.normalized_filter_for(id)?;
        let line_count = block.lines.len();
        let needs_rebuild = {
            let cache = self.filter_cache.borrow();
            !cache.get(&id).is_some_and(|c| {
                c.query_lower == query_lower
                    && c.errors_only == errors_only
                    && c.block_line_count == line_count
            })
        };
        if needs_rebuild {
            let matched_indices: Vec<usize> = block
                .lines
                .iter()
                .enumerate()
                .filter_map(|(idx, line)| {
                    line_matches_filter(line, &query_lower, errors_only).then_some(idx)
                })
                .collect();
            self.filter_cache.borrow_mut().insert(
                id,
                CachedBlockFilter {
                    query_lower,
                    errors_only,
                    block_line_count: line_count,
                    matched_indices,
                },
            );
        }
        let cache = self.filter_cache.borrow();
        let entry = cache.get(&id)?;
        Some(f(&entry.matched_indices))
    }

    pub fn filtered_match_count(&self, block: &CommandBlock) -> Option<usize> {
        self.with_filtered_indices(block, |indices| indices.len())
    }

    pub fn selectable_ids(&self) -> Vec<BlockId> {
        let mut ids: Vec<BlockId> = self.blocks.iter().map(|b| b.summary.id).collect();
        if let Some(active) = &self.active_block {
            ids.push(active.id);
        }
        ids
    }

    pub fn select_prev(&mut self) -> Option<BlockId> {
        let ids = self.selectable_ids();
        if ids.is_empty() {
            self.selected_block = None;
            self.pending_scroll_to_block.set(None);
            return None;
        }
        let next = match self.selected_block {
            None => *ids.last().unwrap(),
            Some(cur) => {
                if let Some(pos) = ids.iter().position(|id| *id == cur) {
                    ids[pos.saturating_sub(1)]
                } else {
                    *ids.last().unwrap()
                }
            }
        };
        self.selected_block = Some(next);
        self.pending_scroll_to_block.set(Some(next));
        self.pinned_to_bottom = false;
        Some(next)
    }

    pub fn select_next(&mut self) -> Option<BlockId> {
        let ids = self.selectable_ids();
        if ids.is_empty() {
            self.selected_block = None;
            self.pending_scroll_to_block.set(None);
            return None;
        }
        let next = match self.selected_block {
            None => *ids.last().unwrap(),
            Some(cur) => {
                if let Some(pos) = ids.iter().position(|id| *id == cur) {
                    if pos + 1 < ids.len() {
                        ids[pos + 1]
                    } else {
                        // Moving past the last block returns focus cleanly to the bottom PTY prompt.
                        self.selected_block = None;
                        self.pending_scroll_to_block.set(None);
                        self.pinned_to_bottom = true;
                        self.scroll_handle.scroll_to_bottom();
                        return None;
                    }
                } else {
                    *ids.last().unwrap()
                }
            }
        };
        self.selected_block = Some(next);
        self.pending_scroll_to_block.set(Some(next));
        self.pinned_to_bottom = false;
        Some(next)
    }

    pub fn clear_selection(&mut self) {
        if let Some(prev_filter) = self.filter_open.take() {
            self.measured_heights.borrow_mut().remove(&prev_filter);
        }
        self.selected_block = None;
        self.pending_scroll_to_block.set(None);
    }

    pub fn find_block(&self, id: BlockId) -> Option<&CommandBlock> {
        self.blocks.iter().find(|b| b.summary.id == id)
    }
}

/// Heuristic check for "仅看报错" (Errors Only) filter inside a Block card.
pub fn is_error_like_line(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("error")
        || lower.contains("err:")
        || lower.contains("failed")
        || lower.contains("failure")
        || lower.contains("panic")
        || lower.contains("exception")
        || lower.contains("traceback")
        || lower.contains("fatal")
        || lower.contains("cannot ")
        || lower.contains("not found")
        || lower.contains("denied")
        || text.contains("错误")
        || text.contains("失败")
        || text.contains("异常")
}

pub fn format_memory_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let mib = bytes as f64 / (1024.0 * 1024.0);
    if mib >= 1024.0 {
        format!("{:.1} GB", mib / 1024.0)
    } else if mib >= 10.0 {
        format!("{:.0} MB", mib)
    } else {
        format!("{:.1} MB", mib)
    }
}

pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        if secs < 3600 {
            format!("{}m {:02}s", secs / 60, secs % 60)
        } else {
            format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
        }
    }
}

pub fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
