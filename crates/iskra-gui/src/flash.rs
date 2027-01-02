//! `flash.nvim`-style incremental jump labels and GPU regex hints (`tmux-thumbs` replacement).
//!
//! Operates directly on the client's visible `Frame`s with zero IPC latency. A session labels the
//! panes it is given as [`FlashView`]s: the pane it started in, and with `[flash] scope = "window"`
//! every other visible pane too. The first view's targets get the best labels.
//! - **Flash Search:** Type 1+ characters -> smart-case matches across the pane get home-row
//!   jump badges sorted by distance from the cursor, automatically excluding any character
//!   that immediately follows a match so continuing to type never collides with jumping.
//! - **GPU Hints:** Instant structured pattern detection (URLs, Nix SRI hashes, `/nix/store/`
//!   paths, file paths with `:line[:col]`, UUIDs, IPv4, git SHAs, emails) with 1- or 2-char
//!   home-row labels. Picking one asks for the [`HintAction`], one more key.
//!   A line the terminal soft-wrapped is scanned as one, so a token that goes over the pane's
//!   edge is one target with all of its text.

use std::collections::HashSet;

use iskra_config::FlashScope;
use iskra_config::open::OpenConfig;
use iskra_proto::PaneId;
use iskra_vt::{Cell, CellWidth, Frame, ROW_DECOR_LINE};

use crate::links::{is_openable_url, linked_pane};

/// Home-row prioritized single-key label alphabet (lowercase first, uppercase overflow).
const FLASH_LABELS: &[char] = &[
    'a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', 'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p',
    'z', 'x', 'c', 'v', 'b', 'n', 'm', 'A', 'S', 'D', 'F', 'G', 'H', 'J', 'K', 'L', 'Q', 'W', 'E',
    'R', 'T', 'Y', 'U', 'I', 'O', 'P', 'Z', 'X', 'C', 'V', 'B', 'N', 'M',
];

/// Lowercase-only home-row alphabet for zero-Shift Hints labels (2-char prefix when >26 targets).
const HINT_LABELS: &[char] = &[
    'a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', 'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p',
    'z', 'x', 'c', 'v', 'b', 'n', 'm',
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintAction {
    Yank,
    Paste,
    Open,
    /// Paste the hinted text into an agent pane (Slice 7A.1).
    Send,
    Select,
}

impl HintAction {
    /// In the order the menu offers them.
    pub const ALL: [Self; 5] = [
        Self::Yank,
        Self::Paste,
        Self::Open,
        Self::Send,
        Self::Select,
    ];

    /// The key that carries the action out on a picked target: what Copy Mode uses for the same
    /// thing, where it has a key for it.
    pub fn key(self) -> char {
        match self {
            Self::Yank => 'y',
            Self::Paste => 'p',
            Self::Open => 'o',
            Self::Send => 'a',
            Self::Select => 'v',
        }
    }

    pub fn from_key(key: char) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Yank => "YANK",
            Self::Paste => "PASTE",
            Self::Open => "OPEN",
            Self::Send => "SEND",
            Self::Select => "SELECT",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintKind {
    Hyperlink,
    Url,
    NixHash,
    NixPath,
    Uuid,
    Path,
    Ip,
    GitSha,
    Email,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashMode {
    /// Incremental `flash.nvim`-style character search with live jump labels.
    Search,
    /// Structured token hints (`tmux-thumbs` / `flash` token select).
    /// `action` is carried out on the picked target; with `None`, the pick asks for one.
    Hints { action: Option<HintAction> },
}

/// One pane a session labels: its viewport, and the spot its targets are ranked from.
#[derive(Debug, Clone, Copy)]
pub struct FlashView<'a> {
    pub pane: PaneId,
    pub frame: &'a Frame,
    /// Viewport `(row, col)`; the targets closest to it get the home-row labels.
    pub origin: (u16, u16),
}

impl<'a> FlashView<'a> {
    /// A pane ranked from its cursor, or from its bottom row when the cursor is scrolled out of
    /// view: the newest output is there.
    pub fn at_cursor(pane: PaneId, frame: &'a Frame) -> Self {
        let origin = frame
            .cursor
            .map_or((frame.rows.saturating_sub(1), 0), |c| (c.y, c.x));
        Self {
            pane,
            frame,
            origin,
        }
    }
}

/// A single labeled jump target on a pane's visible viewport. It runs from `(row, start_col)` to
/// `(end_row, end_col)` the way text does: to the pane's edge and on from the next row's start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashTarget {
    /// The pane the target is in.
    pub pane: PaneId,
    /// 0-based viewport row the target starts on.
    pub row: u16,
    /// Inclusive 0-based start column, on `row`.
    pub start_col: u16,
    /// 0-based viewport row the target ends on: `row`, or a later one for a hint token that a
    /// soft wrap carried over.
    pub end_row: u16,
    /// Inclusive 0-based end column, on `end_row`.
    pub end_col: u16,
    /// Viewport column where the GPU badge label should be drawn.
    pub label_col: u16,
    /// Assigned 1- or 2-character jump label (`""` if overflow in Search mode).
    pub label: String,
    /// Matched plain UTF-8 text.
    pub text: String,
    /// Optional structured hint classification.
    pub hint_kind: Option<HintKind>,
}

impl FlashTarget {
    fn is_at_the_place_of(&self, other: &Self) -> bool {
        (self.pane, self.row, self.start_col) == (other.pane, other.row, other.start_col)
            && (self.end_row, self.end_col) == (other.end_row, other.end_col)
            && self.text == other.text
    }

    /// The label this target had among `shown`.
    fn label_in<'a>(&self, shown: &'a [Self]) -> Option<&'a str> {
        let before = shown.iter().find(|t| self.is_at_the_place_of(t))?;
        Some(before.label.as_str()).filter(|label| !label.is_empty())
    }

    /// The inclusive columns the target covers on viewport `row` of a pane `cols` wide, or
    /// `None` when it has nothing on that row.
    pub fn cols_on_row(&self, row: u16, cols: u16) -> Option<(u16, u16)> {
        span_cols_on_row(
            (self.row, self.start_col),
            (self.end_row, self.end_col),
            row,
            cols,
        )
    }
}

/// The inclusive columns that text running from `start` to `end` (`(row, col)`, both inclusive)
/// covers on `row` of a pane `cols` wide.
fn span_cols_on_row(start: (u16, u16), end: (u16, u16), row: u16, cols: u16) -> Option<(u16, u16)> {
    if row < start.0 || row > end.0 {
        return None;
    }
    let first = if row == start.0 { start.1 } else { 0 };
    let last = if row == end.0 {
        end.1
    } else {
        cols.checked_sub(1)?
    };
    (first <= last).then_some((first, last))
}

/// Result of feeding a keypress into `FlashSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlashOutcome {
    /// State updated; redraw overlay.
    Continue,
    /// User picked a target via its label or `Enter`, and for a hint what to do with it
    /// (`None`: a flash jump).
    Picked {
        target: FlashTarget,
        action: Option<HintAction>,
    },
    /// User cancelled with `Esc`.
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct FlashSession {
    pub mode: FlashMode,
    pub query: String,
    /// For 2-char Hint labels, stores the first typed prefix char.
    pub label_prefix: Option<char>,
    /// The hint target whose action is being asked for. The next key is a [`HintAction::key`].
    pub picked: Option<FlashTarget>,
    /// Whether the session labels only the pane it started in or every visible pane. Whoever
    /// drives the session passes the views to match.
    pub scope: FlashScope,
    /// The panes labeled at the last recompute, the pane the session started in first.
    pub panes: Vec<PaneId>,
    /// Currently visible targets with assigned labels.
    pub targets: Vec<FlashTarget>,
}

impl FlashSession {
    pub fn new_search(views: &[FlashView<'_>], scope: FlashScope) -> Self {
        Self::new(FlashMode::Search, views, scope)
    }

    pub fn new_hints(
        views: &[FlashView<'_>],
        scope: FlashScope,
        action: Option<HintAction>,
    ) -> Self {
        Self::new(FlashMode::Hints { action }, views, scope)
    }

    fn new(mode: FlashMode, views: &[FlashView<'_>], scope: FlashScope) -> Self {
        let mut sess = Self {
            mode,
            query: String::new(),
            label_prefix: None,
            picked: None,
            scope,
            panes: Vec::new(),
            targets: Vec::new(),
        };
        sess.recompute(views);
        sess
    }

    /// The panes changed by themselves: find the targets again. One that is still there keeps its
    /// label, which may have been read already.
    pub fn refresh(&mut self, views: &[FlashView<'_>]) {
        let shown = std::mem::take(&mut self.targets);
        self.find_targets(views, &shown);
        // A program that redraws itself may move the picked text: follow it. When it is gone there
        // is nothing to act on, and the labels come back.
        self.picked = self.picked.take().and_then(|picked| {
            self.targets
                .iter()
                .filter(|t| {
                    (t.pane, t.hint_kind, &t.text) == (picked.pane, picked.hint_kind, &picked.text)
                })
                .min_by_key(|t| distance_score((picked.row, picked.start_col), t.row, t.start_col))
                .cloned()
        });
    }

    /// Whether `target` is still in play: the picked one alone, or those the typed prefix leaves.
    pub fn is_lit(&self, target: &FlashTarget) -> bool {
        match &self.picked {
            Some(picked) => picked.is_at_the_place_of(target),
            None => self
                .label_prefix
                .is_none_or(|prefix| target.label.starts_with(prefix)),
        }
    }

    /// `target` was chosen: done, unless it is a hint whose action is still to be asked for.
    fn pick(&mut self, target: FlashTarget) -> FlashOutcome {
        match self.mode {
            FlashMode::Hints { action: None } => {
                self.label_prefix = None;
                self.picked = Some(target);
                FlashOutcome::Continue
            }
            FlashMode::Hints { action } => FlashOutcome::Picked { target, action },
            FlashMode::Search => FlashOutcome::Picked {
                target,
                action: None,
            },
        }
    }

    /// Find the targets for a new query or scope, with new labels.
    pub fn recompute(&mut self, views: &[FlashView<'_>]) {
        self.find_targets(views, &[]);
    }

    fn find_targets(&mut self, views: &[FlashView<'_>], shown: &[FlashTarget]) {
        let prev_prefix = self.label_prefix;
        self.panes = views.iter().map(|v| v.pane).collect();
        match self.mode {
            FlashMode::Search => {
                self.label_prefix = None;
                self.targets = compute_search_targets(views, &self.query, shown);
            }
            FlashMode::Hints { .. } => {
                self.targets = compute_hint_targets(views, shown);
                // Keep an in-progress first character of a 2-char hint label across background
                // frame updates in sibling panes as long as targets with that prefix remain.
                self.label_prefix = prev_prefix.filter(|p| {
                    self.targets
                        .iter()
                        .any(|t| t.label.len() > 1 && t.label.starts_with(*p))
                });
            }
        }
    }

    pub fn handle_backspace(&mut self, views: &[FlashView<'_>]) -> FlashOutcome {
        match self.mode {
            FlashMode::Search => {
                if self.query.pop().is_some() {
                    self.recompute(views);
                }
                FlashOutcome::Continue
            }
            FlashMode::Hints { .. } => {
                if self.picked.take().is_some() || self.label_prefix.take().is_some() {
                    FlashOutcome::Continue
                } else {
                    FlashOutcome::Cancelled
                }
            }
        }
    }

    pub fn handle_enter(&mut self) -> FlashOutcome {
        if self.picked.is_some() {
            return FlashOutcome::Continue;
        }
        match self.targets.iter().find(|t| self.is_lit(t)).cloned() {
            Some(first) => self.pick(first),
            None => FlashOutcome::Cancelled,
        }
    }

    /// Process a typed printable character.
    pub fn handle_char(&mut self, ch: char, views: &[FlashView<'_>]) -> FlashOutcome {
        match self.mode {
            FlashMode::Search => {
                // If we already have a non-empty query, check if `ch` is an active jump label.
                // Because all next-match continuation chars are excluded from labels, this
                // never collides with continuing to type a valid match!
                if !self.query.is_empty()
                    && let Some(target) = self
                        .targets
                        .iter()
                        .find(|t| t.label.len() == 1 && t.label.starts_with(ch))
                        .cloned()
                {
                    return self.pick(target);
                }
                self.query.push(ch);
                self.recompute(views);
                FlashOutcome::Continue
            }
            FlashMode::Hints { .. } => {
                let lower = ch.to_ascii_lowercase();
                if let Some(target) = &self.picked {
                    return match HintAction::from_key(lower) {
                        Some(action) => FlashOutcome::Picked {
                            target: target.clone(),
                            action: Some(action),
                        },
                        None => FlashOutcome::Continue,
                    };
                }
                if let Some(pfx) = self.label_prefix {
                    let mut full = String::with_capacity(2);
                    full.push(pfx);
                    full.push(lower);
                    if let Some(target) = self.targets.iter().find(|t| t.label == full).cloned() {
                        return self.pick(target);
                    }
                    self.label_prefix = None;
                    return FlashOutcome::Continue;
                }
                // Check exact 1-char label first.
                if let Some(target) = self
                    .targets
                    .iter()
                    .find(|t| t.label.len() == 1 && t.label.starts_with(lower))
                    .cloned()
                {
                    return self.pick(target);
                }
                // Check if `lower` is the prefix of any 2-char label.
                if self
                    .targets
                    .iter()
                    .any(|t| t.label.len() == 2 && t.label.starts_with(lower))
                {
                    self.label_prefix = Some(lower);
                }
                FlashOutcome::Continue
            }
        }
    }
}

/// The cell a byte of a [`TextMap`]'s text is in.
#[derive(Debug, Clone, Copy)]
struct CellPos {
    row: u16,
    /// The cell's first column, and its last: one further for a wide cell.
    start_col: u16,
    end_col: u16,
}

/// The visible text of one or more viewport rows, with the cell each byte came from.
struct TextMap {
    text: String,
    cells: Vec<CellPos>,
}

impl TextMap {
    /// The cells of the first and the last byte of `text[b0..b1]`.
    fn span(&self, b0: usize, b1: usize) -> Option<(CellPos, CellPos)> {
        let first = self.cells.get(b0)?;
        let last = self.cells.get(b1.checked_sub(1)?)?;
        Some((*first, *last))
    }
}

/// The text of rows `first..=last`, one after another with nothing in between: one row, or the
/// rows of a soft-wrapped line (see [`logical_lines`]).
fn build_text_map(frame: &Frame, first: u16, last: u16) -> TextMap {
    let cols = frame.cols as usize;
    let rows = usize::from(last.saturating_sub(first)) + 1;
    let mut text = String::with_capacity(cols * rows);
    let mut cells = Vec::with_capacity(cols * rows);

    for row in first..=last {
        let base = row as usize * cols;
        for c in 0..cols {
            let cell = &frame.cells[base + c];
            if matches!(cell.width(), CellWidth::SpacerTail | CellWidth::SpacerHead) {
                continue;
            }
            let start_col = c as u16;
            let end_col = if cell.width() == CellWidth::Wide {
                start_col
                    .saturating_add(1)
                    .min(frame.cols.saturating_sub(1))
            } else {
                start_col
            };
            let piece = if cell.text.is_empty() {
                " "
            } else {
                cell.text.as_str()
            };
            text.push_str(piece);
            let pos = CellPos {
                row,
                start_col,
                end_col,
            };
            cells.resize(text.len(), pos);
        }
    }

    // Trim trailing spaces so hint scanners and search don't inspect blank tails. Blanks at the
    // end of a row that wrapped are in the middle of the line, and stay.
    let trimmed_len = text.trim_end_matches(' ').len();
    text.truncate(trimmed_len);
    cells.truncate(trimmed_len);

    TextMap { text, cells }
}

/// The viewport split into lines as the program printed them: `(first, last)` rows, a row and
/// the rows the terminal soft-wrapped it onto. A line that started above the viewport begins at
/// its first visible row.
fn logical_lines(frame: &Frame) -> Vec<(u16, u16)> {
    let mut lines = Vec::with_capacity(frame.rows as usize);
    let mut first = 0u16;
    for row in 1..frame.rows {
        if !frame.row_continues_previous(row) {
            lines.push((first, row - 1));
            first = row;
        }
    }
    if frame.rows > 0 {
        lines.push((first, frame.rows - 1));
    }
    lines
}

fn distance_score(origin: (u16, u16), row: u16, col: u16) -> u32 {
    let dr = origin.0.abs_diff(row) as u32;
    let dc = origin.1.abs_diff(col) as u32;
    dr * 64 + dc
}

/// Compute `flash.nvim`-style search targets with automatic next-character label exclusion.
/// Labels go to the first view's matches first, closest to its origin, then to the next view's.
/// Those that are among `shown` keep the labels they have there.
pub fn compute_search_targets(
    views: &[FlashView<'_>],
    query: &str,
    shown: &[FlashTarget],
) -> Vec<FlashTarget> {
    if query.is_empty() {
        return Vec::new();
    }
    let case_sensitive = query.chars().any(char::is_uppercase);
    let needle = if case_sensitive {
        query.to_string()
    } else {
        query.to_lowercase()
    };

    // A character that follows a match in any pane is never a label, so typing on always narrows.
    let mut blocked_chars: HashSet<char> = HashSet::new();
    let mut targets = Vec::new();
    for view in views {
        let mut found = scan_search_matches(view, &needle, case_sensitive, &mut blocked_chars);
        sort_closest_first(&mut found, view.origin);
        targets.append(&mut found);
    }

    // Assign single-char labels skipping any `blocked_chars`.
    for target in &mut targets {
        let kept = target.label_in(shown).and_then(|l| l.chars().next());
        if let Some(label) = kept.filter(|ch| !blocked_chars.contains(ch)) {
            target.label.push(label);
            blocked_chars.insert(label);
        }
    }
    let mut label_iter = FLASH_LABELS
        .iter()
        .copied()
        .filter(|ch| !blocked_chars.contains(ch));
    for target in targets.iter_mut().filter(|t| t.label.is_empty()) {
        if let Some(lbl) = label_iter.next() {
            target.label.push(lbl);
        }
    }
    targets
}

/// Sort closest to `origin` first so home-row keys land right where you're looking.
fn sort_closest_first(targets: &mut [FlashTarget], origin: (u16, u16)) {
    targets.sort_by_key(|t| {
        (
            distance_score(origin, t.row, t.start_col),
            t.row,
            t.start_col,
        )
    });
}

/// Unlabeled matches of `needle` in one pane, adding the character after each to `blocked_chars`.
fn scan_search_matches(
    view: &FlashView<'_>,
    needle: &str,
    case_sensitive: bool,
    blocked_chars: &mut HashSet<char>,
) -> Vec<FlashTarget> {
    let frame = view.frame;
    let mut matches = Vec::new();
    if frame.cols == 0 || frame.rows == 0 {
        return matches;
    }

    for r in 0..frame.rows {
        let map = build_text_map(frame, r, r);
        if map.text.is_empty() {
            continue;
        }

        // Build case-folded string + byte offset map into `map.text` when case-insensitive.
        let (hay, hay_to_orig_start, hay_to_orig_end): (String, Vec<usize>, Vec<usize>) =
            if case_sensitive {
                let starts: Vec<usize> = (0..map.text.len()).collect();
                let ends: Vec<usize> = (0..map.text.len()).collect();
                (map.text.clone(), starts, ends)
            } else {
                let mut lowered = String::with_capacity(map.text.len());
                let mut starts = Vec::with_capacity(map.text.len());
                let mut ends = Vec::with_capacity(map.text.len());
                for (orig_idx, ch) in map.text.char_indices() {
                    let orig_end = orig_idx + ch.len_utf8() - 1;
                    for lc in ch.to_lowercase() {
                        let start_len = lowered.len();
                        lowered.push(lc);
                        for _ in start_len..lowered.len() {
                            starts.push(orig_idx);
                            ends.push(orig_end);
                        }
                    }
                }
                (lowered, starts, ends)
            };

        let mut pos = 0usize;
        while pos + needle.len() <= hay.len() {
            let Some(rel) = hay[pos..].find(needle) else {
                break;
            };
            let h0 = pos + rel;
            let h1 = h0 + needle.len();
            let orig_b0 = hay_to_orig_start[h0];
            let orig_b1 = hay_to_orig_end[h1 - 1];
            let start_col = map.cells[orig_b0].start_col;
            let end_col = map.cells[orig_b1].end_col;

            // Record the character immediately following this match so we never assign it as a
            // jump label (`flash.nvim`'s signature collision-free typing rule).
            if let Some(nc) = map.text[orig_b1 + 1..].chars().next() {
                blocked_chars.insert(nc);
                if !case_sensitive {
                    for lc in nc.to_lowercase() {
                        blocked_chars.insert(lc);
                    }
                    for uc in nc.to_uppercase() {
                        blocked_chars.insert(uc);
                    }
                }
            }

            let label_col = if end_col + 1 < frame.cols {
                end_col + 1
            } else {
                start_col
            };
            matches.push(FlashTarget {
                pane: view.pane,
                row: r,
                start_col,
                end_row: r,
                end_col,
                label_col,
                label: String::new(),
                text: map.text[orig_b0..=orig_b1].to_string(),
                hint_kind: None,
            });

            // Advance by 1 char so overlapping/repeated runs still find subsequent occurrences.
            let step = hay[h0..].chars().next().map_or(1, char::len_utf8);
            pos = h0 + step;
        }
    }
    matches
}

fn is_blank_cell(cell: &Cell) -> bool {
    cell.width() == CellWidth::Narrow && (cell.text.is_empty() || cell.text.as_str() == " ")
}

fn is_wide_hyperlink_tail(row_cells: &[Cell], col: usize) -> bool {
    col > 0
        && row_cells[col].width() == CellWidth::SpacerTail
        && row_cells[col - 1].width() == CellWidth::Wide
        && row_cells[col - 1].has_hyperlink()
}

/// Return `(query_col, start_col, end_col)` for the contiguous OSC 8 hyperlink span containing
/// `(row, col)` on `frame`, or `None` if that cell is not part of an OSC 8 hyperlink.
pub fn osc8_span_at(frame: &Frame, row: u16, col: u16) -> Option<(u16, u16, u16)> {
    if row >= frame.rows || col >= frame.cols {
        return None;
    }
    let cols = frame.cols as usize;
    let base = row as usize * cols;
    let row_cells = &frame.cells[base..base + cols];
    let mut c = col as usize;
    if !row_cells[c].has_hyperlink() {
        if is_wide_hyperlink_tail(row_cells, c) {
            c -= 1;
        } else {
            return None;
        }
    }
    let query_col = c as u16;
    let mut start = c;
    while start > 0
        && (row_cells[start - 1].has_hyperlink() || is_wide_hyperlink_tail(row_cells, start - 1))
    {
        start -= 1;
    }
    let mut end = c;
    while end + 1 < cols
        && (row_cells[end + 1].has_hyperlink() || is_wide_hyperlink_tail(row_cells, end + 1))
    {
        end += 1;
    }
    while start < c && is_blank_cell(&row_cells[start]) {
        start += 1;
    }
    while end > c && is_blank_cell(&row_cells[end]) {
        end -= 1;
    }
    Some((query_col, start as u16, end as u16))
}

/// Detect contiguous non-blank OSC 8 hyperlink spans `(start_col, end_col, visible_text)` on `row`.
fn scan_row_osc8_spans(frame: &Frame, row: u16) -> Vec<(u16, u16, String)> {
    let cols = frame.cols as usize;
    let base = row as usize * cols;
    let row_cells = &frame.cells[base..base + cols];
    let mut spans = Vec::new();
    let mut c = 0usize;
    while c < cols {
        if !row_cells[c].has_hyperlink()
            || matches!(
                row_cells[c].width(),
                CellWidth::SpacerTail | CellWidth::SpacerHead
            )
        {
            c += 1;
            continue;
        }
        let run_start = c;
        let mut run_end = c;
        while run_end + 1 < cols
            && (row_cells[run_end + 1].has_hyperlink()
                || is_wide_hyperlink_tail(row_cells, run_end + 1))
        {
            run_end += 1;
        }
        c = run_end + 1;

        let mut start = run_start;
        let mut end = run_end;
        while start <= end && is_blank_cell(&row_cells[start]) {
            start += 1;
        }
        while end > start && is_blank_cell(&row_cells[end]) {
            end -= 1;
        }
        if start > end || is_blank_cell(&row_cells[start]) {
            continue;
        }

        let mut text = String::new();
        for cell in &row_cells[start..=end] {
            if matches!(cell.width(), CellWidth::SpacerTail | CellWidth::SpacerHead) {
                continue;
            }
            if cell.text.is_empty() {
                text.push(' ');
            } else {
                text.push_str(cell.text.as_str());
            }
        }
        if text.trim().is_empty() {
            continue;
        }
        spans.push((start as u16, end as u16, text));
    }
    spans
}

/// Return `(start_col, end_col, url)` for a plain-text URL covering `(row, col)` on `frame` that a
/// click opens: one for the desktop, a link to a pane, or one that `rules` take. The URL is whole
/// even when a soft wrap splits it over rows; the columns are the part of it on `row`.
pub fn plain_url_at(
    frame: &Frame,
    row: u16,
    col: u16,
    rules: &OpenConfig,
) -> Option<(u16, u16, String)> {
    token_at(frame, row, col, |text| {
        scan_row_urls(text)
            .into_iter()
            .filter(|&(b0, b1)| {
                let url = &text[b0..b1];
                is_openable_url(url) || linked_pane(url).is_some() || rules.takes_address(url)
            })
            .collect()
    })
}

/// [`plain_url_at`] for a file path, with its `:line[:col]` when it has one: the tokens hints
/// label as paths.
pub fn plain_path_at(frame: &Frame, row: u16, col: u16) -> Option<(u16, u16, String)> {
    token_at(frame, row, col, |text| {
        scan_row_hints(text)
            .into_iter()
            .filter(|(_, _, kind)| matches!(kind, HintKind::Path | HintKind::NixPath))
            .map(|(b0, b1, _)| (b0, b1))
            .collect()
    })
}

/// What there is to open at the view's origin: the target hints would label there, or else the
/// plain word, which may name a file as `README.md` does. Hints leave such words out, since most
/// are not files; here the user points at one.
pub fn open_target_at(view: &FlashView<'_>) -> Option<FlashTarget> {
    let (row, col) = view.origin;
    let covers = |t: &FlashTarget| {
        t.cols_on_row(row, view.frame.cols)
            .is_some_and(|(first, last)| (first..=last).contains(&col))
    };
    if let Some(target) = scan_hint_targets(view).into_iter().find(covers) {
        return Some(target);
    }
    let (start_col, end_col, text) = token_at(view.frame, row, col, |text| {
        words(text)
            .map(|(start, end)| (start, start + location_len(&text[start..end])))
            .collect()
    })?;
    Some(FlashTarget {
        pane: view.pane,
        row,
        start_col,
        end_row: row,
        end_col,
        label_col: start_col,
        label: String::new(),
        text,
        hint_kind: Some(HintKind::Path),
    })
}

/// The token covering `(row, col)` among those `scan` finds, as byte ranges, in the line there:
/// its columns on `row`, and its text, whole.
fn token_at(
    frame: &Frame,
    row: u16,
    col: u16,
    scan: impl Fn(&str) -> Vec<(usize, usize)>,
) -> Option<(u16, u16, String)> {
    if row >= frame.rows || col >= frame.cols {
        return None;
    }
    let (first, last) = logical_lines(frame)
        .into_iter()
        .find(|&(first, last)| (first..=last).contains(&row))?;
    let map = build_text_map(frame, first, last);
    scan(&map.text).into_iter().find_map(|(b0, b1)| {
        let (start, end) = map.span(b0, b1)?;
        let (c0, c1) = span_cols_on_row(
            (start.row, start.start_col),
            (end.row, end.end_col),
            row,
            frame.cols,
        )?;
        (c0..=c1)
            .contains(&col)
            .then(|| (c0, c1, map.text[b0..b1].to_string()))
    })
}

/// Detect structured terminal tokens (OSC 8 hyperlinks, URLs, Nix SRI hashes, Nix store paths,
/// file paths, UUIDs, IPv4 addresses, git SHAs, emails) and assign 1- or 2-character home-row labels.
/// The first view's tokens are labeled first, closest to its origin (typically the cursor at the
/// bottom of the pane, so recent output gets `a`, `s`, `d`, `f`), then the next view's. Those that
/// are among `shown` keep the labels they have there.
pub fn compute_hint_targets(views: &[FlashView<'_>], shown: &[FlashTarget]) -> Vec<FlashTarget> {
    let mut targets = Vec::new();
    for view in views {
        let mut found = scan_hint_targets(view);
        sort_closest_first(&mut found, view.origin);
        targets.append(&mut found);
    }
    assign_hint_labels(&mut targets, shown);
    targets
}

/// Unlabeled hint tokens in one pane.
fn scan_hint_targets(view: &FlashView<'_>) -> Vec<FlashTarget> {
    let frame = view.frame;
    let mut targets = Vec::new();
    if frame.cols == 0 || frame.rows == 0 {
        return targets;
    }

    for (first, last) in logical_lines(frame) {
        // An OSC 8 link is a target on each row it is on: its address comes from the terminal,
        // whole, whichever row is picked.
        let mut osc8_spans: Vec<(u16, u16, u16)> = Vec::new();
        for r in first..=last {
            if (frame.row_decor_flags(r as usize) & ROW_DECOR_LINE) == 0 {
                continue;
            }
            for (start_col, end_col, text) in scan_row_osc8_spans(frame, r) {
                osc8_spans.push((r, start_col, end_col));
                targets.push(FlashTarget {
                    pane: view.pane,
                    row: r,
                    start_col,
                    end_row: r,
                    end_col,
                    label_col: start_col,
                    label: String::new(),
                    text,
                    hint_kind: Some(HintKind::Hyperlink),
                });
            }
        }

        let map = build_text_map(frame, first, last);
        if map.text.is_empty() {
            continue;
        }
        for (b0, b1, kind) in scan_row_hints(&map.text) {
            let Some((start, end)) = map.span(b0, b1) else {
                continue;
            };
            let (start, end) = ((start.row, start.start_col), (end.row, end.end_col));
            // OSC 8 hyperlink spans supersede overlapping plain-text matches so we never draw
            // duplicate labels and always resolve the authoritative OSC 8 URI.
            if osc8_spans.iter().any(|&(r, hs, he)| {
                span_cols_on_row(start, end, r, frame.cols)
                    .is_some_and(|(c0, c1)| c0 <= he && hs <= c1)
            }) {
                continue;
            }
            targets.push(FlashTarget {
                pane: view.pane,
                row: start.0,
                start_col: start.1,
                end_row: end.0,
                end_col: end.1,
                label_col: start.1,
                label: String::new(),
                text: map.text[b0..b1].to_string(),
                hint_kind: Some(kind),
            });
        }
    }
    targets
}

/// Assign prefix-free labels of one character, or of two when there are more targets than letters.
/// A target that is among `shown` keeps its label, the others get what is left.
fn assign_hint_labels(targets: &mut [FlashTarget], shown: &[FlashTarget]) {
    let mut used: HashSet<String> = HashSet::new();
    for target in targets.iter_mut() {
        target.label = target.label_in(shown).unwrap_or_default().to_string();
        if !target.label.is_empty() {
            used.insert(target.label.clone());
        }
    }
    let starts = |ch: char| used.iter().any(|label| label.starts_with(ch));
    let mut singles: Vec<char> = HINT_LABELS
        .iter()
        .copied()
        .filter(|&ch| !starts(ch))
        .collect();
    let mut prefixes: Vec<char> = HINT_LABELS
        .iter()
        .copied()
        .filter(|&ch| starts(ch) && !used.contains(ch.to_string().as_str()))
        .collect();
    // Single characters stay on the prime home-row keys: a prefix is taken from the end.
    let doubles = used.iter().filter(|label| label.len() > 1).count();
    let missing = targets.iter().filter(|t| t.label.is_empty()).count();
    while singles.len() + prefixes.len() * HINT_LABELS.len() - doubles < missing
        && let Some(prefix) = singles.pop()
    {
        prefixes.push(prefix);
    }
    prefixes.sort_by_key(|ch| HINT_LABELS.iter().position(|label| label == ch));
    let singles = singles.into_iter().map(String::from);
    let doubles = prefixes
        .iter()
        .flat_map(|prefix| HINT_LABELS.iter().map(move |ch| format!("{prefix}{ch}")))
        .filter(|label| !used.contains(label));
    let unlabeled = targets.iter_mut().filter(|t| t.label.is_empty());
    for (target, label) in unlabeled.zip(singles.chain(doubles)) {
        target.label = label;
    }
}

/// Where the addresses in `line` start, and where what follows their scheme does.
fn url_starts(line: &str) -> Vec<(usize, usize)> {
    let in_scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-');
    let mailto = line
        .match_indices("mailto:")
        .map(|(at, s)| (at, at + s.len()));
    line.match_indices("://")
        .filter_map(|(at, s)| {
            let scheme = &line[..at];
            let start = scheme.trim_end_matches(in_scheme).len();
            // `\nhttps://`, as in a quoted string.
            let start = start + usize::from(scheme[..start].ends_with('\\'));
            let scheme = scheme.get(start..).unwrap_or_default();
            // One we know may have something in front: `url.https://`, `git+https://`.
            let known = KNOWN_SCHEMES.iter().find(|known| {
                scheme
                    .strip_suffix(*known)
                    .is_some_and(|before| !before.ends_with(|c: char| c.is_ascii_alphanumeric()))
            });
            let scheme = match known {
                Some(known) => known,
                None => scheme.trim_start_matches(|c: char| !c.is_ascii_alphabetic()),
            };
            (scheme.len() >= 2).then(|| (at - scheme.len(), at + s.len()))
        })
        .chain(mailto)
        .collect()
}

/// Schemes that are found behind a `.`, `+` or `-`, which could be part of a scheme.
const KNOWN_SCHEMES: &[&str] = &["https", "http", "ftps", "ftp", "file", "ssh"];

/// Scan a single line for non-overlapping URLs, preferring longer spans.
fn scan_row_urls(line: &str) -> Vec<(usize, usize)> {
    let mut raw: Vec<(usize, usize)> = Vec::new();
    for (start, from) in url_starts(line) {
        let end = trim_url_tail(line, start, url_end(line, from));
        let url = &line[start..end];
        if end > from && (!url.starts_with("iskra://") || linked_pane(url).is_some()) {
            raw.push((start, end));
        }
    }
    raw.sort_by(|a, b| (b.1 - b.0).cmp(&(a.1 - a.0)).then_with(|| a.0.cmp(&b.0)));
    let mut accepted: Vec<(usize, usize)> = Vec::new();
    for (s, e) in raw {
        if !accepted.iter().any(|&(as_, ae)| s < ae && as_ < e) {
            accepted.push((s, e));
        }
    }
    accepted.sort_by_key(|&(s, _)| s);
    accepted
}

/// Scan a single trimmed line for structured tokens, returning non-overlapping `(byte_start, byte_end, HintKind)`.
fn scan_row_hints(line: &str) -> Vec<(usize, usize, HintKind)> {
    let mut candidates: Vec<(usize, usize, u8, HintKind)> = Vec::new();
    let bytes = line.as_bytes();

    // 1. URLs (priority 10)
    for (start, end) in scan_row_urls(line) {
        candidates.push((start, end, 10, HintKind::Url));
    }

    // 2. Nix SRI hashes (priority 9): `sha256-...`, `sha512-...`, `sha1-...`
    for prefix in ["sha256-", "sha512-", "sha1-"] {
        let mut search_from = 0usize;
        while let Some(rel) = line[search_from..].find(prefix) {
            let start = search_from + rel;
            if start > 0 && is_ident_byte(bytes[start - 1]) {
                search_from = start + 1;
                continue;
            }
            let mut end = start + prefix.len();
            while end < bytes.len() && is_base64_byte(bytes[end]) {
                end += 1;
            }
            let payload_len = end - (start + prefix.len());
            if payload_len >= 24 {
                candidates.push((start, end, 9, HintKind::NixHash));
            }
            search_from = end.max(start + 1);
        }
    }

    // 3. Nix store paths (priority 9): `/nix/store/<32-char-nixbase32>-...`
    {
        let prefix = "/nix/store/";
        let mut search_from = 0usize;
        while let Some(rel) = line[search_from..].find(prefix) {
            let start = search_from + rel;
            let mut end = start + prefix.len();
            while end < bytes.len() && is_path_byte(bytes[end]) {
                end += 1;
            }
            end = trim_path_tail(bytes, start, end);
            if end >= start + prefix.len() + 34 {
                candidates.push((start, end, 9, HintKind::NixPath));
            }
            search_from = end.max(start + 1);
        }
    }

    // 4. Token-based detectors (UUID, Path, Email, IPv4, Git SHA)
    for (start, end) in words(line) {
        let tok = &line[start..end];
        let location = &tok[..location_len(tok)];

        if is_uuid(tok) {
            candidates.push((start, end, 8, HintKind::Uuid));
        } else if is_email(tok) {
            candidates.push((start, end, 7, HintKind::Email));
        } else if is_ipv4_token(tok) {
            candidates.push((start, end, 7, HintKind::Ip));
        } else if is_file_path(location) {
            candidates.push((start, start + location.len(), 6, HintKind::Path));
        } else if is_git_sha(tok) {
            candidates.push((start, end, 5, HintKind::GitSha));
        }
    }

    // Resolve overlaps: higher priority wins, then longer span, then earlier start.
    candidates.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| (b.1 - b.0).cmp(&(a.1 - a.0)))
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut accepted: Vec<(usize, usize, HintKind)> = Vec::new();
    for (s, e, _, kind) in candidates {
        if !accepted.iter().any(|&(as_, ae, _)| s < ae && as_ < e) {
            accepted.push((s, e, kind));
        }
    }
    accepted.sort_by_key(|&(s, _, _)| s);
    accepted
}

/// The words of `line` as byte ranges, without the punctuation around them.
fn words(line: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let bytes = line.as_bytes();
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let start = at + bytes[at..].iter().position(|&b| !is_token_delim(b))?;
        let len = bytes[start..].iter().position(|&b| is_token_delim(b));
        at = len.map_or(bytes.len(), |len| start + len);
        Some(strip_wrappers(bytes, start, at))
    })
    .filter(|(start, end)| start < end)
}

fn is_url_char(c: char) -> bool {
    (c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '<' | '>' | '`' | '|'))
        || is_foreign_letter(c)
}

/// A letter or digit that is not ASCII, or an accent put on the letter before it.
fn is_foreign_letter(c: char) -> bool {
    !c.is_ascii() && (c.is_alphanumeric() || ('\u{300}'..='\u{36f}').contains(&c))
}

/// Where the URL whose scheme ends at `from` ends: at the first character no URL has, or at a `)`,
/// `]` or `}` that it did not open itself. So `[![x](https://a/b.svg)](https://a/c)` has two
/// URLs, and `https://en.wikipedia.org/wiki/Go_(language)` is one.
fn url_end(line: &str, from: usize) -> usize {
    let (mut parens, mut brackets, mut braces) = (0usize, 0usize, 0usize);
    for (at, c) in line[from..].char_indices() {
        let open = match c {
            '(' | ')' => &mut parens,
            '[' | ']' => &mut brackets,
            '{' | '}' => &mut braces,
            _ if is_url_char(c) => continue,
            _ => return from + at,
        };
        if matches!(c, '(' | '[' | '{') {
            *open += 1;
        } else if *open == 0 {
            return from + at;
        } else {
            *open -= 1;
        }
    }
    line.len()
}

fn trim_url_tail(line: &str, start: usize, mut end: usize) -> usize {
    let bytes = line.as_bytes();
    while end > start && matches!(bytes[end - 1], b'.' | b',' | b';' | b':' | b'!' | b'?') {
        end -= 1;
    }
    end
}

fn is_base64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-')
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_path_byte(b: u8) -> bool {
    b > 0x20
        && b < 0x7F
        && !matches!(
            b,
            b'"' | b'\'' | b'<' | b'>' | b'`' | b'|' | b'(' | b')' | b'[' | b']' | b'{' | b'}'
        )
}

fn trim_path_tail(bytes: &[u8], start: usize, mut end: usize) -> usize {
    while end > start && matches!(bytes[end - 1], b'.' | b',' | b';' | b':' | b'!' | b'?') {
        end -= 1;
    }
    end
}

fn is_token_delim(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'"' | b'\''
                | b'`'
                | b'<'
                | b'>'
                | b'|'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b','
                | b';'
        )
}

fn strip_wrappers(bytes: &[u8], mut s: usize, mut e: usize) -> (usize, usize) {
    while s < e && matches!(bytes[s], b':' | b'=' | b'(' | b'[' | b'{') {
        s += 1;
    }
    while e > s && matches!(bytes[e - 1], b'.' | b':' | b'!' | b'?') {
        e -= 1;
    }
    (s, e)
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_email(s: &str) -> bool {
    let Some((user, host)) = s.split_once('@') else {
        return false;
    };
    !user.is_empty()
        && !host.is_empty()
        && !host.contains('@')
        && host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

fn is_ipv4_token(s: &str) -> bool {
    let ip_part = s
        .split_once('/')
        .map_or(s, |(a, _)| a)
        .split_once(':')
        .map_or_else(|| s.split_once('/').map_or(s, |(a, _)| a), |(a, _)| a);
    let mut parts = ip_part.split('.');
    let mut count = 0usize;
    for p in parts.by_ref() {
        if p.is_empty() || p.len() > 3 || p.parse::<u8>().is_err() {
            return false;
        }
        count += 1;
    }
    count == 4
}

/// How much of `tok` is a location. A line of `grep -n` output goes on into the text it matched
/// (`src/a.rs:12:fn`), which is no part of `path:line[:col]`.
fn location_len(tok: &str) -> usize {
    let is_number = |part: &&str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mut parts = tok.split(':');
    let Some(path) = parts.next().filter(|path| path.contains('/')) else {
        return tok.len();
    };
    let numbers: Vec<&str> = parts.take(2).take_while(is_number).collect();
    if numbers.is_empty() {
        return tok.len();
    }
    path.len() + numbers.iter().map(|n| n.len() + 1).sum::<usize>()
}

fn is_file_path(s: &str) -> bool {
    if s.len() < 3 || !s.contains('/') || s.contains("://") {
        return false;
    }
    // Avoid matching simple dates/fractions like `12/31` or `3/4` unless rooted (`/` or `./`).
    let rooted =
        s.starts_with('/') || s.starts_with("./") || s.starts_with("../") || s.starts_with("~/");
    if !rooted {
        let has_alpha = s.chars().any(char::is_alphabetic);
        if !has_alpha {
            return false;
        }
        // Require at least a dot (extension/file) or 2+ slashes (e.g. `crates/iskra-gui/src`).
        let slash_count = s.bytes().filter(|&b| b == b'/').count();
        if slash_count < 2 && !s.contains('.') {
            return false;
        }
    }
    // Must have a non-slash character after the first slash.
    s.chars().any(char::is_alphanumeric)
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || is_foreign_letter(c)
                || matches!(c, '/' | '.' | '_' | '-' | '~' | '@' | '+' | ':')
        })
}

fn is_git_sha(s: &str) -> bool {
    let len = s.len();
    if !(7..=64).contains(&len) {
        return false;
    }
    if !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    let has_hex_letter = s.bytes().any(|b| matches!(b, b'a'..=b'f'));
    // Require both digits and hex letters (or long >= 32 hex digest) to avoid English words / plain numbers.
    (has_digit && has_hex_letter) || len >= 32
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_config::open::{Builtin, OpenAction};
    use iskra_vt::{CellText, Rgb};

    /// `frame` as the only pane of a session, ranked from its top-left corner.
    fn one_pane(frame: &Frame) -> [FlashView<'_>; 1] {
        [FlashView {
            pane: PaneId(1),
            frame,
            origin: (0, 0),
        }]
    }

    fn frame_from_lines(lines: &[&str], cols: u16) -> Frame {
        let mut f = Frame::blank(cols, lines.len() as u16, Rgb::default(), Rgb::default());
        for (r, line) in lines.iter().enumerate() {
            for (c, ch) in line.chars().enumerate() {
                if c < cols as usize {
                    f.cells[r * cols as usize + c].text = CellText::from_char(ch);
                }
            }
        }
        f.refresh_row_metadata();
        f
    }

    #[test]
    fn a_url_ends_at_a_bracket_it_did_not_open() {
        let urls = |line: &str| -> Vec<String> {
            let frame = frame_from_lines(&[line], 120);
            let mut found: Vec<String> = (0..120)
                .filter_map(|col| {
                    plain_url_at(&frame, 0, col, &OpenConfig::default()).map(|(_, _, url)| url)
                })
                .collect();
            found.dedup();
            found
        };
        assert_eq!(
            urls("[![x](https://a.example/b.svg)](https://a.example/c)"),
            ["https://a.example/b.svg", "https://a.example/c"]
        );
        assert_eq!(
            urls("(see https://en.wikipedia.org/wiki/Go_(language)), or http://[::1]:80/a[0]."),
            [
                "https://en.wikipedia.org/wiki/Go_(language)",
                "http://[::1]:80/a[0]"
            ]
        );
        assert_eq!(
            urls("{https://a.example/b},{https://a.example/items/{id}}"),
            ["https://a.example/b", "https://a.example/items/{id}"]
        );
        // A pane's address is a link, one that names no pane is only text — for clicks and hints.
        let line =
            "build in iskra://pane/42, not iskra://pane/x or iskra://pane/42/close or ssh://host";
        assert_eq!(urls(line), ["iskra://pane/42"]);
        let frame = frame_from_lines(&[line], 120);
        let hinted_urls: Vec<String> = compute_hint_targets(&one_pane(&frame), &[])
            .into_iter()
            .filter(|t| t.hint_kind == Some(HintKind::Url))
            .map(|t| t.text)
            .collect();
        assert_eq!(hinted_urls, ["iskra://pane/42", "ssh://host"]);
    }

    #[test]
    fn an_address_of_any_scheme_is_found_and_clicked_when_a_rule_takes_it() {
        let found = |line: &str| -> Vec<String> {
            scan_row_urls(line)
                .into_iter()
                .map(|(start, end)| line[start..end].to_string())
                .collect()
        };
        assert_eq!(
            found("s3://b/k sftp://h/x (postgres://u@h/db), 1.https://a.io mailto:a@b.io"),
            [
                "s3://b/k",
                "sftp://h/x",
                "postgres://u@h/db",
                "https://a.io",
                "mailto:a@b.io"
            ]
        );
        assert_eq!(
            found(r#"url.https://a.io "x\nhttps://b.io" git+https://c.io c://d ://e f://"#),
            ["https://a.io", "https://b.io", "https://c.io"]
        );

        let frame = frame_from_lines(&["get s3://b/k"], 20);
        let mut rules = OpenConfig::default();
        assert_eq!(plain_url_at(&frame, 0, 6, &rules), None);
        rules.default_uri = OpenAction::builtin(Builtin::Yank);
        assert_eq!(
            plain_url_at(&frame, 0, 6, &rules),
            Some((4, 11, "s3://b/k".to_string()))
        );
    }

    #[test]
    fn addresses_and_paths_may_have_letters_of_any_language() {
        let line = "see https://pl.wikipedia.org/wiki/Łódź, and ./zdjęcia/żółw.png:3 → done";
        let hints: Vec<&str> = scan_row_hints(line)
            .into_iter()
            .map(|(start, end, _)| &line[start..end])
            .collect();
        assert_eq!(
            hints,
            ["https://pl.wikipedia.org/wiki/Łódź", "./zdjęcia/żółw.png:3"]
        );
        // Quotes and punctuation of other languages end them.
        let line = "„https://a.example/ż” 「https://b.example/語」";
        let urls: Vec<&str> = scan_row_urls(line)
            .into_iter()
            .map(|(start, end)| &line[start..end])
            .collect();
        assert_eq!(urls, ["https://a.example/ż", "https://b.example/語"]);
    }

    #[test]
    fn output_in_another_place_leaves_the_labels_on_their_targets() {
        let label_of = |targets: &[FlashTarget], text: &str| {
            let found = targets.iter().find(|t| t.text == text);
            found.map(|t| t.label.clone()).expect("a target")
        };
        let before = frame_from_lines(&["/a/one.rs", "/b/two.rs", "", ""], 20);
        let after = frame_from_lines(&["/a/one.rs", "/b/two.rs", "/c/three.rs", "/d/4.rs"], 20);
        let mut hints = FlashSession::new_hints(&one_pane(&before), FlashScope::Pane, None);
        let shown = hints.targets.clone();
        hints.refresh(&one_pane(&after));
        assert_eq!(hints.targets.len(), 4);
        for text in ["/a/one.rs", "/b/two.rs"] {
            assert_eq!(label_of(&hints.targets, text), label_of(&shown, text));
        }
        let labels: HashSet<&str> = hints.targets.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels.len(), 4, "{labels:?}");

        // So many more that two letters are needed: no label is the start of another.
        let lines: Vec<String> = (0..60)
            .map(|i| format!("/x/{i:03}.rs /y/{i:03}.rs"))
            .collect();
        let mut lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        lines[..2].copy_from_slice(&["/a/one.rs", "/b/two.rs"]);
        hints.refresh(&one_pane(&frame_from_lines(&lines, 30)));
        for text in ["/a/one.rs", "/b/two.rs"] {
            assert_eq!(label_of(&hints.targets, text), label_of(&shown, text));
        }
        let labels: Vec<&str> = hints.targets.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels.len(), 118);
        for (i, label) in labels.iter().enumerate() {
            assert!(!label.is_empty());
            let clash = labels
                .iter()
                .enumerate()
                .any(|(j, other)| i != j && other.starts_with(label));
            assert!(!clash, "{label} in {labels:?}");
        }

        // A search: new matches nearer to the cursor get the letters that are left.
        let before = frame_from_lines(&["", "", "zq far"], 20);
        let after = frame_from_lines(&["zq near", "", "zq far"], 20);
        let mut search = FlashSession::new_search(&one_pane(&before), FlashScope::Pane);
        search.query = "zq".to_string();
        search.recompute(&one_pane(&before));
        let label = search.targets[0].label.clone();
        search.refresh(&one_pane(&after));
        let labels: Vec<(u16, &str)> = search
            .targets
            .iter()
            .map(|t| (t.row, t.label.as_str()))
            .collect();
        assert_eq!(labels.len(), 2);
        assert!(labels.contains(&(2, &label)), "{labels:?}");
        assert_ne!(labels[0].1, labels[1].1);
    }

    #[test]
    fn flash_search_excludes_next_chars_from_labels_and_jumps_cleanly() {
        let frame = frame_from_lines(&["error: failed on errno and erra"], 40);
        let mut sess = FlashSession::new_search(&one_pane(&frame), FlashScope::Pane);
        assert_eq!(
            sess.handle_char('e', &one_pane(&frame)),
            FlashOutcome::Continue
        );
        assert_eq!(
            sess.handle_char('r', &one_pane(&frame)),
            FlashOutcome::Continue
        );
        assert_eq!(
            sess.handle_char('r', &one_pane(&frame)),
            FlashOutcome::Continue
        );
        assert_eq!(sess.targets.len(), 3);

        // Next characters following `err` are `o`, `n`, `a` -> none of them may be assigned as labels!
        for t in &sess.targets {
            assert!(!t.label.is_empty());
            let ch = t.label.chars().next().unwrap();
            assert!(
                !matches!(ch, 'o' | 'n' | 'a' | 'O' | 'N' | 'A'),
                "label `{ch}` collided with continuation char"
            );
        }

        // Continuing to type `n` refines to `errno` instead of jumping.
        assert_eq!(
            sess.handle_char('n', &one_pane(&frame)),
            FlashOutcome::Continue
        );
        assert_eq!(sess.targets.len(), 1);
        assert_eq!(sess.targets[0].start_col, 17);

        // Pressing the assigned label jumps immediately to `errno`.
        let lbl = sess.targets[0].label.chars().next().unwrap();
        match sess.handle_char(lbl, &one_pane(&frame)) {
            FlashOutcome::Picked { target, .. } => {
                assert_eq!(target.row, 0);
                assert_eq!(target.start_col, 17);
                assert_eq!(target.end_col, 20);
            }
            other => panic!("expected Picked, got {other:?}"),
        }
    }

    #[test]
    fn hints_detect_urls_nix_hashes_store_paths_files_and_shas() {
        let frame = frame_from_lines(
            &[
                "see https://nixos.org/manual/ (docs) and crates/iskra-gui/src/main.rs:42",
                "hash sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU= commit 9783726a",
                "store /nix/store/lb6c57bqv29hqbq7frl38n8hs5y4z7x1-libghostty-vt/include",
            ],
            90,
        );
        let targets = compute_hint_targets(&one_pane(&frame), &[]);
        let texts: Vec<&str> = targets.iter().map(|t| t.text.as_str()).collect();
        assert!(
            texts.contains(&"https://nixos.org/manual/"),
            "got {texts:?}"
        );
        assert!(
            texts.contains(&"crates/iskra-gui/src/main.rs:42"),
            "got {texts:?}"
        );
        assert!(
            texts.contains(&"sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="),
            "got {texts:?}"
        );
        assert!(texts.contains(&"9783726a"), "got {texts:?}");
        assert!(
            texts.contains(&"/nix/store/lb6c57bqv29hqbq7frl38n8hs5y4z7x1-libghostty-vt/include"),
            "got {texts:?}"
        );
    }

    #[test]
    fn enter_after_the_first_letter_of_a_label_takes_one_that_has_it() {
        let lines: Vec<String> = (0..35)
            .map(|i| format!("commit {:07x}a", 0x100000 + i))
            .collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let frame = frame_from_lines(&refs, 40);
        let views = one_pane(&frame);
        let mut sess = FlashSession::new_hints(&views, FlashScope::Pane, None);
        let typed = sess
            .targets
            .iter()
            .filter(|t| t.label.len() == 2)
            .filter_map(|t| t.label.chars().next())
            .find(|c| !sess.targets[0].label.starts_with(*c))
            .expect("another first letter");
        assert!(matches!(
            sess.handle_char(typed, &views),
            FlashOutcome::Continue
        ));
        assert_eq!(sess.handle_enter(), FlashOutcome::Continue);
        let picked = sess.picked.as_ref().expect("nothing picked");
        assert!(picked.label.starts_with(typed), "{}", picked.label);
    }

    #[test]
    fn what_is_under_the_cursor_to_open_is_a_hint_target_or_a_plain_word() {
        let frame = frame_from_lines(
            &["(README.md:12:3), see src/a.rs:7: https://example.org/x"],
            60,
        );
        let at = |col| {
            let view = FlashView {
                pane: PaneId(1),
                frame: &frame,
                origin: (0, col),
            };
            open_target_at(&view).map(|t| (t.text, t.hint_kind))
        };
        let path = |text: &str| Some((text.to_string(), Some(HintKind::Path)));
        assert_eq!(at(0), None, "a bracket");
        assert_eq!(at(1), path("README.md:12:3"));
        assert_eq!(at(14), path("README.md:12:3"));
        assert_eq!(at(17), None, "a blank");
        assert_eq!(at(24), path("src/a.rs:7"));
        assert_eq!(
            at(45),
            Some(("https://example.org/x".to_string(), Some(HintKind::Url)))
        );
    }

    #[test]
    fn a_picked_hint_waits_for_the_key_of_an_action() {
        let frame = frame_from_lines(&["/a/one.rs", "/b/two.rs"], 20);
        let views = one_pane(&frame);
        let mut hints = FlashSession::new_hints(&views, FlashScope::Pane, None);
        let second = hints.targets[1].clone();
        let label = second.label.chars().next().unwrap();
        let lit = |hints: &FlashSession| -> Vec<String> {
            let lit = hints.targets.iter().filter(|t| hints.is_lit(t));
            lit.map(|t| t.text.clone()).collect()
        };

        assert_eq!(hints.handle_char(label, &views), FlashOutcome::Continue);
        assert_eq!(lit(&hints), ["/b/two.rs"]);
        // Neither a key that is no action nor Enter does anything.
        assert_eq!(hints.handle_char('x', &views), FlashOutcome::Continue);
        assert_eq!(hints.handle_enter(), FlashOutcome::Continue);
        assert_eq!(hints.picked.as_ref(), Some(&second));

        // Backspace goes back to the labels, and from there out.
        assert_eq!(hints.handle_backspace(&views), FlashOutcome::Continue);
        assert_eq!(lit(&hints).len(), 2);
        assert_eq!(
            hints.clone().handle_backspace(&views),
            FlashOutcome::Cancelled
        );

        for action in HintAction::ALL {
            let mut hints = hints.clone();
            hints.handle_char(label, &views);
            assert_eq!(
                hints.handle_char(action.key(), &views),
                FlashOutcome::Picked {
                    target: second.clone(),
                    action: Some(action),
                }
            );
        }
    }

    #[test]
    fn a_picked_hint_follows_its_text_and_is_dropped_with_it() {
        let before = frame_from_lines(&["/a/one.rs", "/b/two.rs", ""], 20);
        let moved = frame_from_lines(&["/a/one.rs", "", "/b/two.rs"], 20);
        let gone = frame_from_lines(&["/a/one.rs", "", ""], 20);
        let mut hints = FlashSession::new_hints(&one_pane(&before), FlashScope::Pane, None);
        let label = hints.targets[1].label.chars().next().unwrap();
        hints.handle_char(label, &one_pane(&before));

        hints.refresh(&one_pane(&moved));
        let picked = hints.picked.as_ref().expect("still picked");
        assert_eq!((picked.row, picked.text.as_str()), (2, "/b/two.rs"));

        hints.refresh(&one_pane(&gone));
        assert_eq!(hints.picked, None);
    }

    #[test]
    fn hints_assign_prefix_free_two_char_labels_above_26_targets() {
        let mut lines = Vec::new();
        for i in 0..35 {
            lines.push(format!("commit {:07x}a", 0x100000 + i));
        }
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let frame = frame_from_lines(&refs, 40);
        let targets = compute_hint_targets(&one_pane(&frame), &[]);
        assert_eq!(targets.len(), 35);

        let labels: Vec<&str> = targets.iter().map(|t| t.label.as_str()).collect();
        // Every label is unique and no 1-char label is a prefix of a 2-char label.
        let unique: HashSet<&str> = labels.iter().copied().collect();
        assert_eq!(unique.len(), 35);
        for a in &labels {
            for b in &labels {
                if a != b {
                    assert!(
                        !b.starts_with(a),
                        "prefix collision between `{a}` and `{b}`"
                    );
                }
            }
        }
    }

    #[test]
    fn plain_url_at_detects_openable_urls_and_handles_punctuation_and_nesting() {
        let frame = frame_from_lines(
            &[
                "see (https://example.org/a_(b)) and https://a.com/?next=http://b.com, ssh://host/x",
                "ipv6 http://[::1]:8080/healthz and mailto:hi@example.org.",
            ],
            90,
        );
        // Inside first URL (balanced parens kept, outer closing paren trimmed).
        let (s, e, u) = plain_url_at(&frame, 0, 10, &OpenConfig::default()).expect("first url");
        assert_eq!(u, "https://example.org/a_(b)");
        assert_eq!((s, e), (5, 29));
        // Outer closing paren is outside the URL.
        assert_eq!(plain_url_at(&frame, 0, 30, &OpenConfig::default()), None);
        // Hovering over the nested `http://b.com` query value resolves the full outer URL.
        let (_, _, nested) =
            plain_url_at(&frame, 0, 62, &OpenConfig::default()).expect("outer url");
        assert_eq!(nested, "https://a.com/?next=http://b.com");
        // Non-openable scheme `ssh://` is not advertised for Ctrl+click.
        assert_eq!(plain_url_at(&frame, 0, 74, &OpenConfig::default()), None);
        // IPv6 bracketed URL and mailto.
        let (_, _, ipv6) = plain_url_at(&frame, 1, 10, &OpenConfig::default()).expect("ipv6 url");
        assert_eq!(ipv6, "http://[::1]:8080/healthz");
        let (_, _, mail) = plain_url_at(&frame, 1, 40, &OpenConfig::default()).expect("mailto");
        assert_eq!(mail, "mailto:hi@example.org");
    }

    #[test]
    fn osc8_span_at_and_hints_detect_hyperlinks_without_duplicate_labels() {
        let mut frame = frame_from_lines(
            &[
                "open [PR #42] or https://short.link and crates/a/b.rs",
                "    blank-only-below    ",
            ],
            60,
        );
        // Mark `[PR #42]` (cols 5..=12) as OSC 8 hyperlink.
        for cell in &mut frame.cells[5..=12] {
            cell.set_has_hyperlink(true);
        }
        // Mark `https://short.link` (cols 17..=34) as OSC 8 hyperlink too (must deduplicate with Url hint).
        for cell in &mut frame.cells[17..=34] {
            cell.set_has_hyperlink(true);
        }
        // Mark blank spaces on row 1 (cols 0..=3) as OSC 8 hyperlink (must be ignored by hints).
        for c in 0..4 {
            frame.cells[60 + c].set_has_hyperlink(true);
        }
        frame.refresh_row_metadata();

        assert_eq!(osc8_span_at(&frame, 0, 8), Some((8, 5, 12)));
        assert_eq!(osc8_span_at(&frame, 0, 0), None);

        let targets = compute_hint_targets(&one_pane(&frame), &[]);
        // Should have 3 targets: `[PR #42]` (Hyperlink), `https://short.link` (Hyperlink, not duplicated),
        // and `crates/a/b.rs` (Path).
        assert_eq!(targets.len(), 3, "got {targets:?}");
        let pr = targets.iter().find(|t| t.text == "[PR #42]").unwrap();
        assert_eq!(pr.hint_kind, Some(HintKind::Hyperlink));
        assert_eq!((pr.start_col, pr.end_col), (5, 12));

        let url = targets
            .iter()
            .find(|t| t.text == "https://short.link")
            .unwrap();
        assert_eq!(url.hint_kind, Some(HintKind::Hyperlink));

        let path = targets.iter().find(|t| t.text == "crates/a/b.rs").unwrap();
        assert_eq!(path.hint_kind, Some(HintKind::Path));
    }

    #[test]
    fn the_first_pane_keeps_the_best_labels_when_a_second_pane_is_hinted_too() {
        let here = frame_from_lines(&["see https://example.org/here"], 40);
        let mut lines = Vec::new();
        for i in 0..30 {
            lines.push(format!("commit {:07x}a", 0x100000 + i));
        }
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let there = frame_from_lines(&refs, 40);
        let views = [
            FlashView::at_cursor(PaneId(1), &here),
            FlashView::at_cursor(PaneId(2), &there),
        ];

        let targets = compute_hint_targets(&views, &[]);
        assert_eq!(targets.len(), 31);
        assert_eq!(
            (targets[0].pane, targets[0].label.as_str()),
            (PaneId(1), "a")
        );
        assert!(targets[1..].iter().all(|t| t.pane == PaneId(2)));
        // With no cursor in view, the other pane is ranked from its bottom row.
        assert_eq!(targets[1].row, 29);
    }

    #[test]
    fn flash_search_labels_every_pane_and_blocks_continuations_from_all_of_them() {
        let here = frame_from_lines(&["cargo test"], 20);
        let there = frame_from_lines(&["cars and cards"], 20);
        let views = [
            FlashView::at_cursor(PaneId(1), &here),
            FlashView::at_cursor(PaneId(2), &there),
        ];
        let mut sess = FlashSession::new_search(&views, FlashScope::Window);
        for ch in "car".chars() {
            assert_eq!(sess.handle_char(ch, &views), FlashOutcome::Continue);
        }

        let panes: Vec<PaneId> = sess.targets.iter().map(|t| t.pane).collect();
        assert_eq!(panes, [PaneId(1), PaneId(2), PaneId(2)]);
        // `g` continues `cargo` here, `s` and `d` continue `cars` and `cards` over there.
        for t in &sess.targets {
            assert!(
                !matches!(t.label.as_str(), "g" | "s" | "d"),
                "label `{}` collides with a continuation",
                t.label
            );
        }

        let label = sess.targets[2].label.chars().next().unwrap();
        match sess.handle_char(label, &views) {
            FlashOutcome::Picked { target, .. } => {
                assert_eq!((target.pane, target.start_col), (PaneId(2), 9));
            }
            other => panic!("expected Picked, got {other:?}"),
        }
    }

    /// `lines` on a pane `cols` wide, where the rows numbered in `continuations` go on from
    /// the row above them, as the terminal marks a row a line soft-wrapped onto.
    fn wrapped_frame(lines: &[&str], cols: u16, continuations: &[usize]) -> Frame {
        let mut f = frame_from_lines(lines, cols);
        for &row in continuations {
            f.cells[row * cols as usize].flags |= iskra_vt::CELL_FLAG_WRAP_CONTINUATION;
        }
        f
    }

    #[test]
    fn a_token_that_a_soft_wrap_carries_over_is_one_hint_with_all_of_its_text() {
        let lines = [
            "see https://example.",
            "org/docs/a and crate",
            "s/iskra-gui/src/main",
            ".rs:42 done",
            "next/line.rs",
        ];
        let frame = wrapped_frame(&lines, 20, &[1, 2, 3]);
        let targets = compute_hint_targets(&one_pane(&frame), &[]);
        let found: Vec<_> = targets
            .iter()
            .map(|t| {
                (
                    t.text.as_str(),
                    (t.row, t.start_col),
                    (t.end_row, t.end_col),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("https://example.org/docs/a", (0, 4), (1, 9)),
                ("crates/iskra-gui/src/main.rs:42", (1, 15), (3, 5)),
                ("next/line.rs", (4, 0), (4, 11)),
            ]
        );
        // What a target covers row by row: to the pane's edge, then on from the next row's start.
        let path = &targets[1];
        assert_eq!(path.cols_on_row(0, 20), None);
        assert_eq!(path.cols_on_row(1, 20), Some((15, 19)));
        assert_eq!(path.cols_on_row(2, 20), Some((0, 19)));
        assert_eq!(path.cols_on_row(3, 20), Some((0, 5)));

        // The same rows, each a line of its own, are read one by one.
        let frame = frame_from_lines(&lines, 20);
        let targets = compute_hint_targets(&one_pane(&frame), &[]);
        let texts: Vec<&str> = targets.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "https://example",
                "org/docs/a",
                "s/iskra-gui/src/main",
                "next/line.rs"
            ]
        );
        assert!(targets.iter().all(|t| t.row == t.end_row));
    }

    #[test]
    fn blanks_at_the_end_of_a_wrapped_row_still_end_a_token() {
        // The line wrapped after two blanks, so `src/a.rs` and `b/c.rs` are two words.
        let frame = wrapped_frame(&["see src/a.rs  ", "b/c.rs"], 14, &[1]);
        let targets = compute_hint_targets(&one_pane(&frame), &[]);
        let texts: Vec<&str> = targets.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["src/a.rs", "b/c.rs"]);
    }

    #[test]
    fn a_plain_url_under_the_pointer_is_whole_on_either_row_of_a_soft_wrap() {
        let frame = wrapped_frame(&["see https://example.", "org/docs/a and more"], 20, &[1]);
        let url = "https://example.org/docs/a".to_string();
        assert_eq!(
            plain_url_at(&frame, 0, 10, &OpenConfig::default()),
            Some((4, 19, url.clone()))
        );
        assert_eq!(
            plain_url_at(&frame, 1, 2, &OpenConfig::default()),
            Some((0, 9, url))
        );
        assert_eq!(plain_url_at(&frame, 0, 1, &OpenConfig::default()), None);
        assert_eq!(plain_url_at(&frame, 1, 12, &OpenConfig::default()), None);
    }

    #[test]
    fn a_plain_path_under_the_pointer_comes_with_its_position_and_nothing_else() {
        let frame = frame_from_lines(
            &[
                "error in (crates/a/src/lib.rs:42:7).",
                "src/a.rs:12:fn main",
                "see https://example.org/a/b.html",
            ],
            40,
        );
        let path_at = |row, col| plain_path_at(&frame, row, col);
        assert_eq!(
            path_at(0, 12),
            Some((10, 33, "crates/a/src/lib.rs:42:7".to_string()))
        );
        assert_eq!(path_at(0, 3), None);
        // `grep -n` runs the location into the text it matched.
        assert_eq!(path_at(1, 0), Some((0, 10, "src/a.rs:12".to_string())));
        assert_eq!(path_at(1, 12), None);
        // The path of a URL is the URL's.
        assert_eq!(path_at(2, 25), None);

        // Over a soft wrap it is whole on either row.
        let frame = wrapped_frame(&["see crates/a/s", "rc/lib.rs:4 ok"], 14, &[1]);
        let path = "crates/a/src/lib.rs:4".to_string();
        assert_eq!(plain_path_at(&frame, 0, 8), Some((4, 13, path.clone())));
        assert_eq!(plain_path_at(&frame, 1, 3), Some((0, 10, path)));
    }
}
