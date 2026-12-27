//! Vi-style Copy Mode + full-scrollback Search + integrated `flash.nvim` jump/selection.
//!
//! All coordinates use absolute screen rows (`0..scrollbar.total`) so selections and
//! cursor positions survive scrolling across arbitrary scrollback history.

use std::time::{Duration, Instant};

use iskra_config::FlashScope;
use iskra_proto::{
    Direction, PaneId, WireJumpStop, WireScrollbar, WireSearchMatch, WireSelectionMode,
};
use iskra_vt::{CellWidth, Frame, Key};

use crate::flash::{
    FlashMode, FlashOutcome, FlashSession, FlashTarget, FlashView, HintAction, HintKind,
};
use crate::input::InputMods;
use crate::selection::{SelectionMode, word_bounds_at};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindKind {
    ForwardTo,    // f
    BackwardTo,   // F
    ForwardTill,  // t
    BackwardTill, // T
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualSelection {
    pub anchor: (u64, u16),
    pub mode: SelectionMode,
    /// Precomputed inclusive column bounds of the word under `anchor` for `SelectionMode::Word`,
    /// preserving exact word boundaries if `anchor` scrolls out of the viewport.
    pub anchor_word: Option<(u16, u16)>,
}

impl VisualSelection {
    pub fn new(anchor: (u64, u16), mode: SelectionMode) -> Self {
        Self {
            anchor,
            mode,
            anchor_word: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchState {
    pub query: String,
    pub editing: bool,
    pub backward: bool,
    /// Where the cursor was when the prompt opened. Every edit of the query searches from here,
    /// not from the match a shorter query moved the cursor to.
    pub origin: (u64, u16),
    pub matches: Vec<WireSearchMatch>,
    pub current_idx: Option<usize>,
    pub truncated: bool,
}

/// The longest scrollback search, in characters.
const MAX_QUERY_CHARS: usize = 128;

/// Side effect emitted by `CopyMode::handle_key` for `App` to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyCommand {
    None,
    Redraw,
    Exit {
        scroll_bottom: bool,
    },
    ScrollDelta(isize),
    ScrollTop,
    ScrollBottom,
    ScrollToRow(u64),
    /// Move the cursor this many stops up (negative) or down. The server knows
    /// where they are; [`CopyMode::jump_to_row`] finishes it.
    JumpTo(WireJumpStop, isize),
    YankCommandOutput {
        at_row: Option<u64>,
    },
    SelectCommandOutput {
        at_row: Option<u64>,
    },
    SearchScrollback {
        query: String,
        around: (u64, u16),
    },
    YankLocal(String),
    YankRange {
        start_row: u64,
        start_col: u16,
        end_row: u64,
        end_col: u16,
        mode: WireSelectionMode,
    },
    HintYank(String),
    HintPaste(String),
    HintOpen {
        text: String,
        is_url: bool,
    },
    /// Send the OSC 133 output block enclosing `at_row` to an agent pane (`a`).
    SendCommandOutput {
        at_row: Option<u64>,
    },
    /// Send hinted text to an agent pane (hint action `SEND`).
    HintSend(String),
    /// Take a note on this text (`c` on a selection inside the viewport).
    NoteLocal(String),
    /// Take a note on a selection that reaches into scrollback: the server extracts the text.
    NoteRange {
        start_row: u64,
        start_col: u16,
        end_row: u64,
        end_col: u16,
        mode: WireSelectionMode,
    },
    /// Send the pane's notes to its agent (`C`).
    SendNotes,
    /// Paste this text into the pane Copy Mode was reached from, and go back there (`p`).
    PasteBackLocal(String),
    /// The same for a selection that reaches into scrollback: the server extracts the text.
    PasteBackRange {
        start_row: u64,
        start_col: u16,
        end_row: u64,
        end_col: u16,
        mode: WireSelectionMode,
    },
    /// Resolve an OSC 8 hyperlink cell on the server before applying `action` (`Yank`/`Paste`/`Open`/`Send`).
    HintHyperlink {
        row: u16,
        col: u16,
        action: HintAction,
        fallback: String,
    },
    /// A flash or hint label picked in another pane (`[flash] scope = "window"`): `App` moves
    /// Copy Mode there, or carries out the hint action on its text.
    PickInPane {
        target: FlashTarget,
        mode: FlashMode,
    },
}

#[derive(Debug, Clone)]
pub struct CopyMode {
    pub pane: PaneId,
    /// Absolute screen row and 0-based column `(abs_row, col)`.
    pub cursor: (u64, u16),
    pub visual: Option<VisualSelection>,
    pub pending_g: bool,
    pub pending_find: Option<FindKind>,
    pub last_find: Option<(FindKind, char)>,
    pub search: SearchState,
    pub flash: Option<FlashSession>,
    /// If `true`, cancelling the initial Flash/Search prompt exits Copy Mode immediately.
    pub entered_for_prompt: bool,
    /// The selection a mouse copy just yanked and cleared; only the very next key (`c`) can
    /// still note it.
    pub last_mouse_selection: Option<VisualSelection>,
    /// The pane a flash jump or hint `SELECT` brought Copy Mode here from. `p` pastes into it
    /// and returns there; entered in this pane, `p` pastes into this one.
    pub came_from: Option<PaneId>,
    /// Where the view was asked to go, and when, until a frame shows it there.
    asked_offset: Option<(u64, Instant)>,
}

/// A view that has not come by then went somewhere else.
const VIEW_COMES_WITHIN: Duration = Duration::from_secs(1);

impl CopyMode {
    /// The view as it will be: over a slow link the frame shown is some keys behind, and each of
    /// them moved the cursor.
    fn coming_view(&self, sb: WireScrollbar) -> WireScrollbar {
        let coming = self
            .asked_offset
            .filter(|(_, asked)| asked.elapsed() < VIEW_COMES_WITHIN);
        WireScrollbar {
            offset: coming.map_or(sb.offset, |(offset, _)| offset),
            ..sb
        }
    }

    /// The panes that must not move on while this is active: its own, and those with labels to read.
    pub fn panes_to_hold(&self) -> Vec<PaneId> {
        let mut panes = vec![self.pane];
        if let Some(flash) = self.flash.as_ref().filter(|_| self.flash_spans_window()) {
            panes.extend(flash.panes.iter().filter(|&&pane| pane != self.pane));
        }
        panes
    }

    fn scroll_to(&mut self, offset: u64) -> CopyCommand {
        self.asked_offset = Some((offset, Instant::now()));
        CopyCommand::ScrollToRow(offset)
    }

    pub fn enter(pane: PaneId, frame: &Frame, sb: WireScrollbar) -> Self {
        let cur = frame
            .cursor
            .map(|c| (sb.offset + u64::from(c.y), c.x))
            .unwrap_or_else(|| {
                let mid_row = sb.offset + u64::from(frame.rows.saturating_sub(1));
                (mid_row, 0)
            });
        Self::enter_at(pane, cur)
    }

    pub fn enter_at(pane: PaneId, cursor: (u64, u16)) -> Self {
        Self {
            pane,
            cursor,
            visual: None,
            pending_g: false,
            pending_find: None,
            last_find: None,
            search: SearchState::default(),
            flash: None,
            entered_for_prompt: false,
            last_mouse_selection: None,
            came_from: None,
            asked_offset: None,
        }
    }

    /// Begin or replace a visual selection initiated by the mouse.
    pub fn start_mouse_selection(
        &mut self,
        anchor: (u64, u16),
        cursor: (u64, u16),
        mode: SelectionMode,
        frame: &Frame,
        sb: WireScrollbar,
    ) {
        let max_c = frame.cols.saturating_sub(1);
        let anchor = (anchor.0, anchor.1.min(max_c));
        let cursor = (cursor.0, cursor.1.min(max_c));
        let anchor_word = if mode == SelectionMode::Word
            && anchor.0 >= sb.offset
            && anchor.0 < sb.offset + u64::from(frame.rows)
        {
            Some(word_bounds_at(
                frame,
                (anchor.0 - sb.offset) as u16,
                anchor.1,
            ))
        } else {
            None
        };
        self.flash = None;
        self.search.editing = false;
        self.entered_for_prompt = false;
        self.pending_g = false;
        self.pending_find = None;
        self.last_mouse_selection = None;
        self.cursor = cursor;
        self.visual = Some(VisualSelection {
            anchor,
            mode,
            anchor_word,
        });
    }

    /// Enter with a flash jump prompt. `peers` are the other visible panes; a `Window` scope
    /// labels them too.
    pub fn enter_with_flash(
        pane: PaneId,
        frame: &Frame,
        sb: WireScrollbar,
        scope: FlashScope,
        peers: &[FlashView<'_>],
    ) -> Self {
        let mut cm = Self::enter(pane, frame, sb);
        let views = cm.flash_views(scope, frame, sb, peers);
        cm.flash = Some(FlashSession::new_search(&views, scope));
        cm.entered_for_prompt = true;
        cm
    }

    pub fn enter_with_search(
        pane: PaneId,
        frame: &Frame,
        sb: WireScrollbar,
        backward: bool,
    ) -> Self {
        let mut cm = Self::enter(pane, frame, sb);
        cm.search.editing = true;
        cm.search.backward = backward;
        cm.search.origin = cm.cursor;
        cm.entered_for_prompt = true;
        cm
    }

    /// Enter with hint labels shown. `peers` as for [`Self::enter_with_flash`].
    pub fn enter_with_hints(
        pane: PaneId,
        frame: &Frame,
        sb: WireScrollbar,
        scope: FlashScope,
        peers: &[FlashView<'_>],
        action: HintAction,
    ) -> Self {
        let mut cm = Self::enter(pane, frame, sb);
        let views = cm.flash_views(scope, frame, sb, peers);
        cm.flash = Some(FlashSession::new_hints(&views, scope, action));
        cm.entered_for_prompt = true;
        cm
    }

    /// Start a flash jump prompt inside an active Copy Mode session (preserving cursor/selection).
    pub fn start_flash(
        &mut self,
        frame: &Frame,
        sb: WireScrollbar,
        scope: FlashScope,
        peers: &[FlashView<'_>],
    ) {
        let scope = if self.visual.is_some() {
            FlashScope::Pane
        } else {
            scope
        };
        let views = self.flash_views(scope, frame, sb, peers);
        self.search.editing = false;
        self.pending_g = false;
        self.pending_find = None;
        self.flash = Some(FlashSession::new_search(&views, scope));
        self.entered_for_prompt = false;
    }

    /// Start editing a scrollback search inside an active Copy Mode session.
    pub fn start_search(&mut self, backward: bool) {
        self.flash = None;
        self.pending_g = false;
        self.pending_find = None;
        self.search.editing = true;
        self.search.backward = backward;
        self.search.origin = self.cursor;
        self.search.query.clear();
        self.entered_for_prompt = false;
    }

    /// Start hint labels inside an active Copy Mode session. Returns `false` if no targets exist.
    pub fn start_hints(
        &mut self,
        frame: &Frame,
        sb: WireScrollbar,
        scope: FlashScope,
        peers: &[FlashView<'_>],
        action: HintAction,
    ) -> bool {
        let scope = if self.visual.is_some() {
            FlashScope::Pane
        } else {
            scope
        };
        let views = self.flash_views(scope, frame, sb, peers);
        let hints = FlashSession::new_hints(&views, scope, action);
        if hints.targets.is_empty() {
            return false;
        }
        self.search.editing = false;
        self.pending_g = false;
        self.pending_find = None;
        self.flash = Some(hints);
        self.entered_for_prompt = false;
        true
    }

    /// Scroll the viewport and cursor together by `delta` rows.
    pub fn scroll_by(&mut self, delta: isize, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        self.scroll_cursor_by(delta, frame, sb)
    }

    /// Jump cursor and viewport to the top of scrollback.
    pub fn scroll_top(&mut self) -> CopyCommand {
        self.cursor = (0, 0);
        CopyCommand::ScrollTop
    }

    /// Jump cursor and viewport to the bottom of scrollback.
    pub fn scroll_bottom(&mut self, sb: WireScrollbar) -> CopyCommand {
        self.cursor = (sb.total.saturating_sub(1), 0);
        CopyCommand::ScrollBottom
    }

    /// Whether the active flash or hint session labels the other visible panes too. Its caller
    /// then owes [`Self::handle_key`] and [`Self::on_frame_updated`] those panes as `peers`.
    pub fn flash_spans_window(&self) -> bool {
        self.flash
            .as_ref()
            .is_some_and(|fl| fl.scope == FlashScope::Window)
    }

    /// The panes a session of `scope` labels: this one first, ranked from the Copy Mode cursor,
    /// then `peers` when it spans the window.
    fn flash_views<'a>(
        &self,
        scope: FlashScope,
        frame: &'a Frame,
        sb: WireScrollbar,
        peers: &[FlashView<'a>],
    ) -> Vec<FlashView<'a>> {
        let own = FlashView {
            pane: self.pane,
            frame,
            origin: self.viewport_cursor(frame, sb),
        };
        let peers: &[FlashView<'a>] = match scope {
            FlashScope::Pane => &[],
            FlashScope::Window => peers,
        };
        std::iter::once(own).chain(peers.iter().copied()).collect()
    }

    /// Viewport-relative `(row, col)` of the Copy Mode cursor (clamped to current viewport).
    pub fn viewport_cursor(&self, frame: &Frame, sb: WireScrollbar) -> (u16, u16) {
        let max_r = frame.rows.saturating_sub(1);
        let max_c = frame.cols.saturating_sub(1);
        let rel_r = self
            .cursor
            .0
            .saturating_sub(sb.offset)
            .min(u64::from(max_r)) as u16;
        (rel_r, self.cursor.1.min(max_c))
    }

    /// Viewport-relative `(row, col)` only if the Copy Mode cursor is currently visible in the viewport.
    pub fn visible_cursor(&self, frame: &Frame, sb: WireScrollbar) -> Option<(u16, u16)> {
        if self.cursor.0 >= sb.offset && self.cursor.0 < sb.offset + u64::from(frame.rows) {
            let r = (self.cursor.0 - sb.offset) as u16;
            let c = self.cursor.1.min(frame.cols.saturating_sub(1));
            Some((r, c))
        } else {
            None
        }
    }

    /// Inclusive column span `(c0, c1)` selected on viewport row `vp_row`, if visual mode is active.
    pub fn visual_row_span(
        &self,
        frame: &Frame,
        sb: WireScrollbar,
        vp_row: u16,
    ) -> Option<(u16, u16)> {
        let vis = self.visual?;
        if frame.cols == 0 || frame.rows == 0 {
            return None;
        }
        let max_c = frame.cols - 1;
        let abs_row = sb.offset + u64::from(vp_row);
        let a = (vis.anchor.0, vis.anchor.1.min(max_c));
        let b = (self.cursor.0, self.cursor.1.min(max_c));
        let ((sr, sc), (er, ec)) = if a <= b { (a, b) } else { (b, a) };

        if abs_row < sr || abs_row > er {
            return None;
        }
        match vis.mode {
            SelectionMode::Line => Some((0, max_c)),
            SelectionMode::Block => Some((sc.min(ec), sc.max(ec))),
            SelectionMode::Char => {
                let c0 = if abs_row == sr { sc } else { 0 };
                let c1 = if abs_row == er { ec } else { max_c };
                Some((c0, c1))
            }
            SelectionMode::Word => {
                let c0 = if abs_row == sr {
                    word_bounds_at(frame, vp_row, sc).0
                } else {
                    0
                };
                let c1 = if abs_row == er {
                    word_bounds_at(frame, vp_row, ec).1
                } else {
                    max_c
                };
                Some((c0, c1))
            }
        }
    }

    /// Update search matches returned from `iskra-server` and jump to the nearest match.
    pub fn apply_search_results(
        &mut self,
        query: String,
        matches: Vec<WireSearchMatch>,
        truncated: bool,
        frame: &Frame,
        sb: WireScrollbar,
    ) -> CopyCommand {
        if self.search.query != query {
            return CopyCommand::None;
        }
        self.search.matches = matches;
        self.search.truncated = truncated;
        if self.search.matches.is_empty() {
            self.search.current_idx = None;
            return CopyCommand::Redraw;
        }
        // Pick the closest match at or before/after the origin depending on direction.
        let idx = if self.search.backward {
            self.search
                .matches
                .iter()
                .rposition(|m| (m.row, m.start_col) <= self.search.origin)
                .unwrap_or(self.search.matches.len() - 1)
        } else {
            self.search
                .matches
                .iter()
                .position(|m| (m.row, m.start_col) >= self.search.origin)
                .unwrap_or(0)
        };
        self.jump_to_search_index(idx, frame, sb)
    }

    fn jump_to_search_index(
        &mut self,
        idx: usize,
        frame: &Frame,
        sb: WireScrollbar,
    ) -> CopyCommand {
        let Some(&m) = self.search.matches.get(idx) else {
            return CopyCommand::Redraw;
        };
        self.search.current_idx = Some(idx);
        self.cursor = (m.row, m.start_col);
        self.ensure_cursor_visible_cmd(frame, sb)
    }

    fn step_search(&mut self, forward: bool, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        let len = self.search.matches.len();
        if len == 0 {
            return CopyCommand::Redraw;
        }
        let next = match self.search.current_idx {
            Some(i) => {
                if forward {
                    (i + 1) % len
                } else {
                    (i + len - 1) % len
                }
            }
            None => {
                if forward {
                    0
                } else {
                    len - 1
                }
            }
        };
        self.jump_to_search_index(next, frame, sb)
    }

    /// Put the cursor at the start of `row`, scrolling only when it is out of view.
    pub fn jump_to_row(&mut self, row: u64, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        self.cursor = (row.min(sb.total.saturating_sub(1)), 0);
        self.ensure_cursor_visible_cmd(frame, sb)
    }

    fn ensure_cursor_visible_cmd(&mut self, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        let sb = self.coming_view(sb);
        let rows = u64::from(frame.rows.max(1));
        if self.cursor.0 >= sb.offset && self.cursor.0 < sb.offset + rows {
            return CopyCommand::Redraw;
        }
        let half = rows / 2;
        let max_off = sb.total.saturating_sub(rows);
        let target_off = self.cursor.0.saturating_sub(half).min(max_off);
        self.scroll_to(target_off)
    }

    /// Visually select an inclusive absolute row range `(start_row..=end_row)` in Line mode
    /// and scroll the viewport if needed to show the cursor.
    pub fn select_line_range(
        &mut self,
        start_row: u64,
        end_row: u64,
        frame: &Frame,
        sb: WireScrollbar,
    ) -> CopyCommand {
        let max_row = sb.total.saturating_sub(1);
        let max_col = frame.cols.saturating_sub(1);
        let sr = start_row.min(max_row);
        let er = end_row.min(max_row);
        let (sr, er) = if sr <= er { (sr, er) } else { (er, sr) };
        self.last_mouse_selection = None;
        self.visual = Some(VisualSelection::new((sr, 0), SelectionMode::Line));
        self.cursor = (er, max_col);
        self.ensure_cursor_visible_cmd(frame, sb)
    }

    /// The pane's rows are `by` rows further down now (up when negative): old ones above them were
    /// dropped. Everything that names a row stays on its text.
    pub fn rows_moved(&mut self, by: i64) {
        let selections = [&mut self.visual, &mut self.last_mouse_selection];
        let anchors = selections.into_iter().flatten().map(|v| &mut v.anchor.0);
        let matches = self.search.matches.iter_mut().map(|m| &mut m.row);
        for row in anchors
            .chain(matches)
            .chain([&mut self.cursor.0, &mut self.search.origin.0])
        {
            *row = row.saturating_add_signed(by);
        }
    }

    /// Clamp cursor/selection to this pane's current dimensions and refresh active Flash targets.
    pub fn on_frame_updated(&mut self, frame: &Frame, sb: WireScrollbar, peers: &[FlashView<'_>]) {
        let max_row = sb.total.saturating_sub(1);
        let max_col = frame.cols.saturating_sub(1);
        self.cursor.0 = self.cursor.0.min(max_row);
        self.cursor.1 = self.cursor.1.min(max_col);
        for vis in [&mut self.visual, &mut self.last_mouse_selection]
            .into_iter()
            .flatten()
        {
            vis.anchor.0 = vis.anchor.0.min(max_row);
            vis.anchor.1 = vis.anchor.1.min(max_col);
            if let Some((ref mut wl, ref mut wr)) = vis.anchor_word {
                *wl = (*wl).min(max_col);
                *wr = (*wr).min(max_col);
            }
        }
        if let Some(scope) = self.flash.as_ref().map(|fl| fl.scope) {
            let views = self.flash_views(scope, frame, sb, peers);
            if let Some(ref mut flash) = self.flash {
                flash.refresh(&views);
            }
        }
        if self
            .asked_offset
            .is_some_and(|(offset, _)| offset == sb.offset)
        {
            self.asked_offset = None;
        }
    }

    /// Handle a key press/repeat while Copy Mode (or Flash / Hints / Search) is active. `peers`
    /// are the other visible panes, needed while [`Self::flash_spans_window`].
    pub fn handle_key(
        &mut self,
        key: Key,
        utf8: Option<&str>,
        mods: &InputMods,
        frame: &Frame,
        sb: WireScrollbar,
        peers: &[FlashView<'_>],
    ) -> CopyCommand {
        let mouse_selection = self.last_mouse_selection.take();
        // 1. Active Flash or Hints overlay consumes all keys first.
        if let Some(scope) = self.flash.as_ref().map(|fl| fl.scope) {
            let views = self.flash_views(scope, frame, sb, peers);
            return self.handle_flash_key(key, utf8, mods, &views, sb);
        }

        // 2. Active Search prompt input consumes keys next.
        if self.search.editing {
            return self.handle_search_input_key(key, utf8, mods, frame, sb);
        }

        // 3. Pending `f`/`F`/`t`/`T` inline char find.
        if let Some(kind) = self.pending_find.take() {
            if key == Key::Escape {
                return CopyCommand::Redraw;
            }
            if !mods.ctrl
                && !mods.alt
                && !mods.logo
                && let Some(ch) = utf8.and_then(|s| s.chars().next())
                && !ch.is_control()
            {
                self.last_find = Some((kind, ch));
                self.apply_inline_find(kind, ch, frame, sb);
                return CopyCommand::Redraw;
            }
            return CopyCommand::Redraw;
        }

        // 4. Pending `g` (for `gg`).
        if self.pending_g {
            self.pending_g = false;
            if utf8 == Some("g") && !mods.ctrl && !mods.alt {
                self.cursor = (0, 0);
                return CopyCommand::ScrollTop;
            }
            return CopyCommand::Redraw;
        }

        // 5. Standard Vi Copy Mode bindings.
        if mods.ctrl && !mods.alt && !mods.logo {
            let rows = frame.rows.max(1) as isize;
            let half = (rows / 2).max(1);
            match key {
                Key::KeyU => return self.scroll_cursor_by(-half, frame, sb),
                Key::KeyD => return self.scroll_cursor_by(half, frame, sb),
                Key::KeyB => return self.scroll_cursor_by(-rows, frame, sb),
                Key::KeyF => return self.scroll_cursor_by(rows, frame, sb),
                Key::KeyV => {
                    self.toggle_visual(SelectionMode::Block);
                    return CopyCommand::Redraw;
                }
                Key::KeyC => {
                    return CopyCommand::Exit {
                        scroll_bottom: true,
                    };
                }
                _ => return CopyCommand::None,
            }
        }

        match key {
            Key::Escape => {
                if self.visual.take().is_some() {
                    return CopyCommand::Redraw;
                }
                if !self.search.matches.is_empty() {
                    self.search.matches.clear();
                    self.search.current_idx = None;
                    return CopyCommand::Redraw;
                }
                return CopyCommand::Exit {
                    scroll_bottom: true,
                };
            }
            Key::Enter | Key::NumpadEnter => {
                if self.visual.is_some() {
                    return self.build_yank_cmd(frame, sb);
                }
                return CopyCommand::Exit {
                    scroll_bottom: true,
                };
            }
            Key::ArrowLeft => return self.step(Direction::Left, frame, sb),
            Key::ArrowRight => return self.step(Direction::Right, frame, sb),
            Key::ArrowUp => return self.step(Direction::Up, frame, sb),
            Key::ArrowDown => return self.step(Direction::Down, frame, sb),
            Key::PageUp => {
                let rows = frame.rows.max(1) as isize;
                return self.scroll_cursor_by(-rows, frame, sb);
            }
            Key::PageDown => {
                let rows = frame.rows.max(1) as isize;
                return self.scroll_cursor_by(rows, frame, sb);
            }
            Key::Home => {
                self.cursor.1 = 0;
                return CopyCommand::Redraw;
            }
            Key::End => {
                self.move_to_line_end(frame, sb);
                return CopyCommand::Redraw;
            }
            _ => {}
        }

        if mods.alt || mods.logo {
            return CopyCommand::None;
        }

        match utf8 {
            Some("q") => CopyCommand::Exit {
                scroll_bottom: true,
            },
            Some("h") => {
                self.cursor.1 = self.cursor.1.saturating_sub(1);
                CopyCommand::Redraw
            }
            Some("l") => {
                let max_c = frame.cols.saturating_sub(1);
                self.cursor.1 = (self.cursor.1 + 1).min(max_c);
                CopyCommand::Redraw
            }
            Some("k") => self.move_cursor_row(-1, frame, sb),
            Some("j") => self.move_cursor_row(1, frame, sb),
            Some("0") => {
                self.cursor.1 = 0;
                CopyCommand::Redraw
            }
            Some("^") => {
                self.move_to_first_nonblank(frame, sb);
                CopyCommand::Redraw
            }
            Some("$") => {
                self.move_to_line_end(frame, sb);
                CopyCommand::Redraw
            }
            Some("w") => {
                self.move_word_forward(frame, sb, false);
                CopyCommand::Redraw
            }
            Some("W") => {
                self.move_word_forward(frame, sb, true);
                CopyCommand::Redraw
            }
            Some("b") => {
                self.move_word_backward(frame, sb, false);
                CopyCommand::Redraw
            }
            Some("B") => {
                self.move_word_backward(frame, sb, true);
                CopyCommand::Redraw
            }
            Some("e") => {
                self.move_word_end(frame, sb, false);
                CopyCommand::Redraw
            }
            Some("E") => {
                self.move_word_end(frame, sb, true);
                CopyCommand::Redraw
            }
            Some("f") => {
                self.pending_find = Some(FindKind::ForwardTo);
                CopyCommand::Redraw
            }
            Some("F") => {
                self.pending_find = Some(FindKind::BackwardTo);
                CopyCommand::Redraw
            }
            Some("t") => {
                self.pending_find = Some(FindKind::ForwardTill);
                CopyCommand::Redraw
            }
            Some("T") => {
                self.pending_find = Some(FindKind::BackwardTill);
                CopyCommand::Redraw
            }
            Some(";") => {
                if let Some((kind, ch)) = self.last_find {
                    self.apply_inline_find(kind, ch, frame, sb);
                }
                CopyCommand::Redraw
            }
            Some(",") => {
                if let Some((kind, ch)) = self.last_find {
                    let rev = match kind {
                        FindKind::ForwardTo => FindKind::BackwardTo,
                        FindKind::BackwardTo => FindKind::ForwardTo,
                        FindKind::ForwardTill => FindKind::BackwardTill,
                        FindKind::BackwardTill => FindKind::ForwardTill,
                    };
                    self.apply_inline_find(rev, ch, frame, sb);
                }
                CopyCommand::Redraw
            }
            Some("H") => {
                self.cursor.0 = self.coming_view(sb).offset;
                CopyCommand::Redraw
            }
            Some("M") => {
                self.cursor.0 = self.coming_view(sb).offset + u64::from(frame.rows / 2);
                CopyCommand::Redraw
            }
            Some("L") => {
                let last = u64::from(frame.rows.saturating_sub(1));
                self.cursor.0 = self.coming_view(sb).offset + last;
                CopyCommand::Redraw
            }
            Some("g") => {
                self.pending_g = true;
                CopyCommand::Redraw
            }
            Some("G") => {
                self.cursor = (sb.total.saturating_sub(1), 0);
                CopyCommand::ScrollBottom
            }
            Some("{") | Some("[") => CopyCommand::JumpTo(WireJumpStop::Prompt, -1),
            Some("}") | Some("]") => CopyCommand::JumpTo(WireJumpStop::Prompt, 1),
            Some("v") | Some(" ") => {
                self.toggle_visual(SelectionMode::Char);
                CopyCommand::Redraw
            }
            Some("V") => {
                self.toggle_visual(SelectionMode::Line);
                CopyCommand::Redraw
            }
            Some("o") => {
                if let Some(ref mut vis) = self.visual {
                    std::mem::swap(&mut vis.anchor, &mut self.cursor);
                    if vis.mode == SelectionMode::Word {
                        let (r, c) = vis.anchor;
                        if r >= sb.offset && r < sb.offset + u64::from(frame.rows) {
                            let max_c = frame.cols.saturating_sub(1);
                            vis.anchor_word =
                                Some(word_bounds_at(frame, (r - sb.offset) as u16, c.min(max_c)));
                        } else {
                            vis.anchor_word = None;
                        }
                    }
                }
                self.ensure_cursor_visible_cmd(frame, sb)
            }
            Some("O") => CopyCommand::SelectCommandOutput {
                at_row: Some(self.cursor.0),
            },
            Some("Y") => CopyCommand::YankCommandOutput {
                at_row: Some(self.cursor.0),
            },
            Some("a") => CopyCommand::SendCommandOutput {
                at_row: Some(self.cursor.0),
            },
            Some("c") => self.note_selection(mouse_selection, frame, sb),
            Some("C") => CopyCommand::SendNotes,
            Some("y") => {
                if self.visual.is_none() {
                    // `y` without an active selection yanks the current line cleanly.
                    self.visual = Some(VisualSelection::new(
                        (self.cursor.0, 0),
                        SelectionMode::Line,
                    ));
                }
                self.build_yank_cmd(frame, sb)
            }
            Some("p") => self.paste_back_selection(frame, sb),
            // `flash.nvim`-style jump & visual-selection extension!
            // Started inside Copy Mode they stay in this pane: a selection cannot leave it.
            Some("s") => {
                let views = self.flash_views(FlashScope::Pane, frame, sb, &[]);
                self.flash = Some(FlashSession::new_search(&views, FlashScope::Pane));
                self.entered_for_prompt = false;
                CopyCommand::Redraw
            }
            // `flash.nvim` Treesitter-like structured token hint selection (scoped to this pane).
            Some("S") => {
                let views = self.flash_views(FlashScope::Pane, frame, sb, &[]);
                let hints = FlashSession::new_hints(&views, FlashScope::Pane, HintAction::Select);
                if !hints.targets.is_empty() {
                    self.flash = Some(hints);
                    self.entered_for_prompt = false;
                }
                CopyCommand::Redraw
            }
            Some("/") => {
                self.search.editing = true;
                self.search.backward = false;
                self.search.query.clear();
                self.entered_for_prompt = false;
                CopyCommand::Redraw
            }
            Some("?") => {
                self.search.editing = true;
                self.search.backward = true;
                self.search.query.clear();
                self.entered_for_prompt = false;
                CopyCommand::Redraw
            }
            Some("n") => self.step_search(!self.search.backward, frame, sb),
            Some("N") => self.step_search(self.search.backward, frame, sb),
            _ => CopyCommand::None,
        }
    }

    fn handle_flash_key(
        &mut self,
        key: Key,
        utf8: Option<&str>,
        mods: &InputMods,
        views: &[FlashView<'_>],
        sb: WireScrollbar,
    ) -> CopyCommand {
        match key {
            Key::Escape => {
                self.flash = None;
                if self.entered_for_prompt {
                    return CopyCommand::Exit {
                        scroll_bottom: false,
                    };
                }
                return CopyCommand::Redraw;
            }
            Key::Tab => {
                if let Some(ref mut fl) = self.flash {
                    let changed = if mods.shift {
                        fl.cycle_hint_action_prev()
                    } else {
                        fl.cycle_hint_action()
                    };
                    if changed {
                        return CopyCommand::Redraw;
                    }
                }
                return CopyCommand::None;
            }
            Key::Backspace => {
                let outcome = self
                    .flash
                    .as_mut()
                    .map(|fl| fl.handle_backspace(views))
                    .unwrap_or(FlashOutcome::Cancelled);
                if outcome == FlashOutcome::Cancelled {
                    self.flash = None;
                    if self.entered_for_prompt {
                        return CopyCommand::Exit {
                            scroll_bottom: false,
                        };
                    }
                }
                return CopyCommand::Redraw;
            }
            Key::Enter | Key::NumpadEnter => {
                let outcome = self
                    .flash
                    .as_ref()
                    .map(FlashSession::handle_enter)
                    .unwrap_or(FlashOutcome::Cancelled);
                return self.apply_flash_outcome(outcome, sb);
            }
            _ => {}
        }

        if mods.ctrl && key == Key::KeyC {
            self.flash = None;
            if self.entered_for_prompt {
                return CopyCommand::Exit {
                    scroll_bottom: false,
                };
            }
            return CopyCommand::Redraw;
        }

        if !mods.ctrl
            && !mods.alt
            && !mods.logo
            && let Some(ch) = utf8.and_then(|s| s.chars().next())
            && !ch.is_control()
        {
            let outcome = self
                .flash
                .as_mut()
                .map(|fl| fl.handle_char(ch, views))
                .unwrap_or(FlashOutcome::Cancelled);
            return self.apply_flash_outcome(outcome, sb);
        }

        CopyCommand::None
    }

    fn apply_flash_outcome(&mut self, outcome: FlashOutcome, sb: WireScrollbar) -> CopyCommand {
        match outcome {
            FlashOutcome::Continue => CopyCommand::Redraw,
            FlashOutcome::Cancelled => {
                self.flash = None;
                if self.entered_for_prompt {
                    CopyCommand::Exit {
                        scroll_bottom: false,
                    }
                } else {
                    CopyCommand::Redraw
                }
            }
            FlashOutcome::Picked { target, mode } => {
                self.flash = None;
                self.entered_for_prompt = false;
                if target.pane != self.pane {
                    return CopyCommand::PickInPane { target, mode };
                }
                let abs_row = sb.offset + u64::from(target.row);
                match mode {
                    FlashMode::Search => {
                        // When already in Visual mode, jumping forward lands on `end_col` so the
                        // whole target match is included; jumping backward lands on `start_col`!
                        let target_col = match self.visual {
                            Some(vis) if (abs_row, target.end_col) >= vis.anchor => target.end_col,
                            _ => target.start_col,
                        };
                        self.cursor = (abs_row, target_col);
                        CopyCommand::Redraw
                    }
                    FlashMode::Hints { action } => {
                        if action != HintAction::Select
                            && target.hint_kind == Some(HintKind::Hyperlink)
                        {
                            return CopyCommand::HintHyperlink {
                                row: target.row,
                                col: target.start_col,
                                action,
                                fallback: target.text,
                            };
                        }
                        match action {
                            HintAction::Yank => CopyCommand::HintYank(target.text),
                            HintAction::Paste => CopyCommand::HintPaste(target.text),
                            HintAction::Open => CopyCommand::HintOpen {
                                text: target.text,
                                is_url: target.hint_kind == Some(HintKind::Url),
                            },
                            HintAction::Send => CopyCommand::HintSend(target.text),
                            HintAction::Select => {
                                // A token that a soft wrap carried over ends on a later row.
                                let end = (sb.offset + u64::from(target.end_row), target.end_col);
                                if let Some(vis) = self.visual {
                                    // Extend existing visual selection inclusively over the picked token.
                                    if end >= vis.anchor {
                                        self.cursor = end;
                                    } else {
                                        self.cursor = (abs_row, target.start_col);
                                    }
                                } else {
                                    self.visual = Some(VisualSelection::new(
                                        (abs_row, target.start_col),
                                        SelectionMode::Char,
                                    ));
                                    self.cursor = end;
                                }
                                CopyCommand::Redraw
                            }
                        }
                    }
                }
            }
        }
    }

    fn handle_search_input_key(
        &mut self,
        key: Key,
        utf8: Option<&str>,
        mods: &InputMods,
        frame: &Frame,
        sb: WireScrollbar,
    ) -> CopyCommand {
        if mods.ctrl && !mods.alt && !mods.logo {
            match key {
                Key::KeyN => return self.step_search(true, frame, sb),
                Key::KeyP => return self.step_search(false, frame, sb),
                Key::KeyC => {
                    self.search.editing = false;
                    if self.entered_for_prompt {
                        return CopyCommand::Exit {
                            scroll_bottom: true,
                        };
                    }
                    return CopyCommand::Redraw;
                }
                Key::KeyS => {
                    // Seamless handoff from Search bar -> Flash labels on visible viewport!
                    self.search.editing = false;
                    let views = self.flash_views(FlashScope::Pane, frame, sb, &[]);
                    let mut fl = FlashSession::new_search(&views, FlashScope::Pane);
                    fl.query = self.search.query.clone();
                    fl.recompute(&views);
                    self.flash = Some(fl);
                    return CopyCommand::Redraw;
                }
                _ => return CopyCommand::None,
            }
        }

        match key {
            Key::Escape => {
                self.search.editing = false;
                if self.entered_for_prompt {
                    return CopyCommand::Exit {
                        scroll_bottom: true,
                    };
                }
                CopyCommand::Redraw
            }
            Key::Enter | Key::NumpadEnter => {
                self.search.editing = false;
                self.entered_for_prompt = false;
                CopyCommand::Redraw
            }
            Key::ArrowDown => self.step_search(true, frame, sb),
            Key::ArrowUp => self.step_search(false, frame, sb),
            Key::Backspace => {
                if self.search.query.pop().is_some() {
                    if self.search.query.is_empty() {
                        self.search.matches.clear();
                        self.search.current_idx = None;
                        self.search.truncated = false;
                        return CopyCommand::Redraw;
                    }
                    return CopyCommand::SearchScrollback {
                        query: self.search.query.clone(),
                        around: self.search.origin,
                    };
                }
                CopyCommand::Redraw
            }
            _ => {
                if !mods.ctrl
                    && !mods.alt
                    && !mods.logo
                    && let Some(s) = utf8
                {
                    return self.type_into_search(s);
                }
                CopyCommand::None
            }
        }
    }

    /// Whether typed text goes into the search prompt.
    pub fn takes_search_text(&self) -> bool {
        self.search.editing && self.flash.is_none()
    }

    /// Add the first line of `text` to the query, which is one line.
    pub fn paste_into_search(&mut self, text: &str) -> CopyCommand {
        self.type_into_search(text.lines().next().unwrap_or_default())
    }

    fn type_into_search(&mut self, text: &str) -> CopyCommand {
        let room = MAX_QUERY_CHARS.saturating_sub(self.search.query.chars().count());
        let before = self.search.query.len();
        self.search
            .query
            .extend(text.chars().filter(|ch| !ch.is_control()).take(room));
        if self.search.query.len() == before {
            return CopyCommand::None;
        }
        CopyCommand::SearchScrollback {
            query: self.search.query.clone(),
            around: self.search.origin,
        }
    }

    fn toggle_visual(&mut self, mode: SelectionMode) {
        match self.visual {
            Some(vis) if vis.mode == mode => {
                self.visual = None;
            }
            Some(ref mut vis) => {
                vis.mode = mode;
            }
            None => {
                self.visual = Some(VisualSelection::new(self.cursor, mode));
            }
        }
    }

    /// Move the cursor one cell `dir`, as the arrow keys do.
    pub fn step(&mut self, dir: Direction, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        match dir {
            Direction::Left => {
                self.cursor.1 = self.cursor.1.saturating_sub(1);
                CopyCommand::Redraw
            }
            Direction::Right => {
                let max_c = frame.cols.saturating_sub(1);
                self.cursor.1 = (self.cursor.1 + 1).min(max_c);
                CopyCommand::Redraw
            }
            Direction::Up => self.move_cursor_row(-1, frame, sb),
            Direction::Down => self.move_cursor_row(1, frame, sb),
        }
    }

    fn move_cursor_row(&mut self, delta: isize, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        let sb = self.coming_view(sb);
        let max_row = sb.total.saturating_sub(1);
        let next_row = if delta < 0 {
            self.cursor.0.saturating_sub(delta.unsigned_abs() as u64)
        } else {
            (self.cursor.0 + delta as u64).min(max_row)
        };
        self.cursor.0 = next_row;
        let vp_end = sb.offset + u64::from(frame.rows.max(1));
        if next_row < sb.offset {
            self.scroll_to(next_row)
        } else if next_row >= vp_end {
            let new_off = next_row.saturating_sub(u64::from(frame.rows.saturating_sub(1)));
            self.scroll_to(new_off)
        } else {
            CopyCommand::Redraw
        }
    }

    fn scroll_cursor_by(&mut self, delta: isize, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        let sb = self.coming_view(sb);
        let max_row = sb.total.saturating_sub(1);
        self.cursor.0 = if delta < 0 {
            self.cursor.0.saturating_sub(delta.unsigned_abs() as u64)
        } else {
            (self.cursor.0 + delta as u64).min(max_row)
        };
        let rows = u64::from(frame.rows.max(1));
        let max_off = sb.total.saturating_sub(rows);
        let new_off = if delta < 0 {
            sb.offset.saturating_sub(delta.unsigned_abs() as u64)
        } else {
            (sb.offset + delta as u64).min(max_off)
        };
        if new_off != sb.offset {
            self.scroll_to(new_off)
        } else {
            CopyCommand::Redraw
        }
    }

    /// Quote the selection (the one a mouse copy just made, or the line under the cursor) for a
    /// note, then clear the selection so the next note starts fresh. Copy mode stays open.
    fn note_selection(
        &mut self,
        mouse_selection: Option<VisualSelection>,
        frame: &Frame,
        sb: WireScrollbar,
    ) -> CopyCommand {
        if self.visual.is_none() {
            self.visual = mouse_selection;
        }
        if self.visual.is_none() {
            self.visual = Some(VisualSelection::new(
                (self.cursor.0, 0),
                SelectionMode::Line,
            ));
        }
        let cmd = self.build_yank_cmd(frame, sb);
        self.visual = None;
        match cmd {
            CopyCommand::YankLocal(text) => CopyCommand::NoteLocal(text),
            CopyCommand::YankRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => CopyCommand::NoteRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            },
            other => other,
        }
    }

    /// The selection, or like `y` the line under the cursor, as text for the pane Copy Mode was
    /// reached from.
    fn paste_back_selection(&mut self, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        if self.visual.is_none() {
            self.visual = Some(VisualSelection::new(
                (self.cursor.0, 0),
                SelectionMode::Line,
            ));
        }
        match self.build_yank_cmd(frame, sb) {
            CopyCommand::YankLocal(text) => CopyCommand::PasteBackLocal(text),
            CopyCommand::YankRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => CopyCommand::PasteBackRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            },
            other => other,
        }
    }

    /// Yank the active visual selection (if any) without leaving Copy Mode when unselected.
    pub fn yank_or_redraw(&self, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        if self.visual.is_some() {
            self.build_yank_cmd(frame, sb)
        } else {
            CopyCommand::Redraw
        }
    }

    fn build_yank_cmd(&self, frame: &Frame, sb: WireScrollbar) -> CopyCommand {
        let Some(vis) = self.visual else {
            return CopyCommand::Redraw;
        };
        let max_c = frame.cols.saturating_sub(1);
        let a = (vis.anchor.0, vis.anchor.1.min(max_c));
        let b = (self.cursor.0, self.cursor.1.min(max_c));
        let ((sr, sc), (er, ec)) = if a <= b { (a, b) } else { (b, a) };

        let vp_end = sb.offset + u64::from(frame.rows);
        if sr >= sb.offset && er < vp_end {
            // Fast path: selection lies completely inside the visible `Frame` (0 IPC latency).
            let local_sel = crate::selection::Selection {
                pane: self.pane,
                anchor: ((vis.anchor.0 - sb.offset) as u16, vis.anchor.1.min(max_c)),
                head: ((self.cursor.0 - sb.offset) as u16, self.cursor.1.min(max_c)),
                mode: vis.mode,
            };
            CopyCommand::YankLocal(local_sel.extract_text(frame))
        } else {
            // Spans scrollback beyond the visible viewport -> extract cleanly on server.
            let (start_col, end_col) = if vis.mode == SelectionMode::Word {
                let forward = a <= b;
                let exp_sc = if sr >= sb.offset && sr < vp_end {
                    word_bounds_at(frame, (sr - sb.offset) as u16, sc).0
                } else if forward {
                    vis.anchor_word.map_or(sc, |(wl, _)| wl.min(max_c))
                } else {
                    sc
                };
                let exp_ec = if er >= sb.offset && er < vp_end {
                    word_bounds_at(frame, (er - sb.offset) as u16, ec).1
                } else if !forward {
                    vis.anchor_word.map_or(ec, |(_, wr)| wr.min(max_c))
                } else {
                    ec
                };
                (exp_sc, exp_ec)
            } else {
                (sc, ec)
            };
            let wire_mode = match vis.mode {
                SelectionMode::Line => WireSelectionMode::Line,
                SelectionMode::Block => WireSelectionMode::Block,
                SelectionMode::Char | SelectionMode::Word => WireSelectionMode::Char,
            };
            CopyCommand::YankRange {
                start_row: sr,
                start_col,
                end_row: er,
                end_col,
                mode: wire_mode,
            }
        }
    }

    fn row_chars(&self, frame: &Frame, sb: WireScrollbar) -> Option<Vec<(u16, char)>> {
        let (vp_r, _) = self.visible_cursor(frame, sb)?;
        let cols = frame.cols as usize;
        let base = vp_r as usize * cols;
        let mut out = Vec::with_capacity(cols);
        for c in 0..cols {
            let cell = &frame.cells[base + c];
            if matches!(cell.width(), CellWidth::SpacerTail | CellWidth::SpacerHead) {
                continue;
            }
            let ch = cell.text.chars().next().unwrap_or(' ');
            out.push((c as u16, ch));
        }
        Some(out)
    }

    fn move_to_first_nonblank(&mut self, frame: &Frame, sb: WireScrollbar) {
        if let Some(chars) = self.row_chars(frame, sb) {
            if let Some(&(col, _)) = chars.iter().find(|&&(_, ch)| !ch.is_whitespace()) {
                self.cursor.1 = col;
            } else {
                self.cursor.1 = 0;
            }
        }
    }

    fn move_to_line_end(&mut self, frame: &Frame, sb: WireScrollbar) {
        if let Some(chars) = self.row_chars(frame, sb) {
            if let Some(&(col, _)) = chars.iter().rev().find(|&&(_, ch)| !ch.is_whitespace()) {
                self.cursor.1 = col;
            } else {
                self.cursor.1 = 0;
            }
        }
    }

    fn move_word_forward(&mut self, frame: &Frame, sb: WireScrollbar, big_word: bool) {
        let Some(chars) = self.row_chars(frame, sb) else {
            return;
        };
        let Some(mut idx) = chars.iter().position(|&(c, _)| c >= self.cursor.1) else {
            return;
        };
        let start_cls = char_class(chars[idx].1, big_word);
        while idx < chars.len() && char_class(chars[idx].1, big_word) == start_cls {
            idx += 1;
        }
        while idx < chars.len() && char_class(chars[idx].1, big_word) == 0 {
            idx += 1;
        }
        if let Some(&(col, _)) = chars.get(idx) {
            self.cursor.1 = col;
        } else {
            self.move_to_line_end(frame, sb);
        }
    }

    fn move_word_backward(&mut self, frame: &Frame, sb: WireScrollbar, big_word: bool) {
        let Some(chars) = self.row_chars(frame, sb) else {
            return;
        };
        let mut idx = chars
            .iter()
            .position(|&(c, _)| c >= self.cursor.1)
            .unwrap_or(chars.len());
        if idx == 0 {
            self.cursor.1 = 0;
            return;
        }
        idx -= 1;
        while idx > 0 && char_class(chars[idx].1, big_word) == 0 {
            idx -= 1;
        }
        let target_cls = char_class(chars[idx].1, big_word);
        while idx > 0 && char_class(chars[idx - 1].1, big_word) == target_cls {
            idx -= 1;
        }
        self.cursor.1 = chars[idx].0;
    }

    fn move_word_end(&mut self, frame: &Frame, sb: WireScrollbar, big_word: bool) {
        let Some(chars) = self.row_chars(frame, sb) else {
            return;
        };
        let Some(mut idx) = chars.iter().position(|&(c, _)| c >= self.cursor.1) else {
            return;
        };
        if idx + 1 >= chars.len() {
            return;
        }
        idx += 1;
        while idx < chars.len() && char_class(chars[idx].1, big_word) == 0 {
            idx += 1;
        }
        if idx >= chars.len() {
            self.move_to_line_end(frame, sb);
            return;
        }
        let cls = char_class(chars[idx].1, big_word);
        while idx + 1 < chars.len() && char_class(chars[idx + 1].1, big_word) == cls {
            idx += 1;
        }
        self.cursor.1 = chars[idx].0;
    }

    fn apply_inline_find(
        &mut self,
        kind: FindKind,
        target: char,
        frame: &Frame,
        sb: WireScrollbar,
    ) {
        let Some(chars) = self.row_chars(frame, sb) else {
            return;
        };
        if chars.is_empty() {
            return;
        }
        // If the cursor sits on a trailing wide char's `SpacerTail`, treat it as being on that
        // last character rather than wrapping to column 0.
        let cur_idx = chars
            .iter()
            .position(|&(c, _)| c >= self.cursor.1)
            .unwrap_or(chars.len() - 1);
        match kind {
            FindKind::ForwardTo | FindKind::ForwardTill => {
                let start = if kind == FindKind::ForwardTill {
                    cur_idx + 2
                } else {
                    cur_idx + 1
                };
                if start < chars.len()
                    && let Some(rel) = chars[start..].iter().position(|&(_, ch)| ch == target)
                {
                    let hit = start + rel;
                    let dest = if kind == FindKind::ForwardTill {
                        hit.saturating_sub(1)
                    } else {
                        hit
                    };
                    self.cursor.1 = chars[dest].0;
                }
            }
            FindKind::BackwardTo | FindKind::BackwardTill => {
                let end = if kind == FindKind::BackwardTill {
                    cur_idx.saturating_sub(1)
                } else {
                    cur_idx
                };
                if let Some(hit) = chars[..end].iter().rposition(|&(_, ch)| ch == target) {
                    let dest = if kind == FindKind::BackwardTill {
                        (hit + 1).min(chars.len() - 1)
                    } else {
                        hit
                    };
                    self.cursor.1 = chars[dest].0;
                }
            }
        }
    }
}

fn char_class(ch: char, big_word: bool) -> u8 {
    if ch.is_whitespace() {
        0
    } else if big_word || ch.is_alphanumeric() || ch == '_' {
        1
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_vt::{CellText, Rgb};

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
    fn keys_pressed_before_the_view_has_moved_scroll_on_from_where_it_goes() {
        let lines = vec!["x"; 10];
        let frame = frame_from_lines(&lines, 10);
        let at = |offset| WireScrollbar {
            total: 200,
            offset,
            len: 10,
        };
        let mods = InputMods::default();
        let mut cm = CopyMode::enter(PaneId(1), &frame, at(190));
        let start = cm.cursor.0;
        // Every frame still shows row 190.
        for step in 1..=3 {
            assert_eq!(
                cm.scroll_by(-10, &frame, at(190)),
                CopyCommand::ScrollToRow(190 - 10 * step)
            );
            assert_eq!(cm.cursor.0, start - 10 * step);
        }
        cm.handle_key(Key::KeyH, Some("H"), &mods, &frame, at(190), &[]);
        assert_eq!(cm.cursor.0, 160, "the top row of the view to come");
        assert_eq!(
            cm.handle_key(Key::KeyK, Some("k"), &mods, &frame, at(190), &[]),
            CopyCommand::ScrollToRow(159)
        );
        // The view came, and then the wheel moved it.
        cm.on_frame_updated(&frame, at(159), &[]);
        assert_eq!(
            cm.scroll_by(-10, &frame, at(100)),
            CopyCommand::ScrollToRow(90)
        );
    }

    #[test]
    fn flash_jump_and_visual_flash_select_inclusive_span() {
        let frame = frame_from_lines(&["alpha beta gamma delta"], 30);
        let sb = WireScrollbar {
            total: 1,
            offset: 0,
            len: 1,
        };
        let mods = InputMods::default();

        // Enter Copy Mode via Flash, jump to `beta`, press `v`, Flash to `delta`, press `y`!
        let mut cm = CopyMode::enter_with_flash(PaneId(1), &frame, sb, FlashScope::Pane, &[]);
        assert_eq!(
            cm.handle_key(Key::KeyB, Some("b"), &mods, &frame, sb, &[]),
            CopyCommand::Redraw
        );
        assert_eq!(
            cm.handle_key(Key::KeyE, Some("e"), &mods, &frame, sb, &[]),
            CopyCommand::Redraw
        );
        let lbl1 = cm.flash.as_ref().unwrap().targets[0]
            .label
            .chars()
            .next()
            .unwrap();
        let lbl1_str = lbl1.to_string();
        assert_eq!(
            cm.handle_key(Key::Unidentified, Some(&lbl1_str), &mods, &frame, sb, &[]),
            CopyCommand::Redraw
        );
        assert!(cm.flash.is_none());
        assert_eq!(cm.cursor, (0, 6)); // start of "beta"

        // Enter visual char mode & trigger second Flash to "delta".
        cm.handle_key(Key::KeyV, Some("v"), &mods, &frame, sb, &[]);
        cm.handle_key(Key::KeyS, Some("s"), &mods, &frame, sb, &[]);
        cm.handle_key(Key::KeyD, Some("d"), &mods, &frame, sb, &[]);
        cm.handle_key(Key::KeyE, Some("e"), &mods, &frame, sb, &[]);
        let lbl2 = cm.flash.as_ref().unwrap().targets[0]
            .label
            .chars()
            .next()
            .unwrap();
        let lbl2_str = lbl2.to_string();
        cm.handle_key(Key::Unidentified, Some(&lbl2_str), &mods, &frame, sb, &[]);

        // Because we were visually selecting forward, cursor lands on end_col of "de" (col 18)!
        // Wait: "de" matched cols 17..=18 -> yank gives "beta gamma de"!
        // Let's also verify full word match when typing "delta" -> "beta gamma delta".
        cm.handle_key(Key::KeyS, Some("s"), &mods, &frame, sb, &[]);
        for ch in "delta".chars() {
            let s = ch.to_string();
            cm.handle_key(Key::Unidentified, Some(&s), &mods, &frame, sb, &[]);
        }
        cm.handle_key(Key::Enter, None, &mods, &frame, sb, &[]);

        match cm.handle_key(Key::KeyY, Some("y"), &mods, &frame, sb, &[]) {
            CopyCommand::YankLocal(txt) => assert_eq!(txt, "beta gamma delta"),
            other => panic!("expected YankLocal, got {other:?}"),
        }
    }

    #[test]
    fn cross_scrollback_visual_selection_emits_server_yank_range() {
        let frame = frame_from_lines(&["row 10", "row 11"], 20);
        let sb = WireScrollbar {
            total: 20,
            offset: 10,
            len: 2,
        };
        let mods = InputMods::default();
        let mut cm = CopyMode::enter(PaneId(7), &frame, sb);
        cm.cursor = (10, 2);
        cm.handle_key(Key::KeyV, Some("v"), &mods, &frame, sb, &[]);
        // Simulate scrolling up into earlier history.
        cm.cursor = (4, 1);
        match cm.handle_key(Key::KeyY, Some("y"), &mods, &frame, sb, &[]) {
            CopyCommand::YankRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => {
                assert_eq!((start_row, start_col), (4, 1));
                assert_eq!((end_row, end_col), (10, 2));
                assert_eq!(mode, WireSelectionMode::Char);
            }
            other => panic!("expected YankRange, got {other:?}"),
        }
    }

    #[test]
    fn vi_word_and_inline_find_motions_work() {
        let frame = frame_from_lines(&["  foo_bar -> baz(123)"], 30);
        let sb = WireScrollbar {
            total: 1,
            offset: 0,
            len: 1,
        };
        let mods = InputMods::default();
        let mut cm = CopyMode::enter(PaneId(1), &frame, sb);
        cm.cursor = (0, 0);

        cm.handle_key(Key::Unidentified, Some("^"), &mods, &frame, sb, &[]);
        assert_eq!(cm.cursor.1, 2); // 'f'

        cm.handle_key(Key::Unidentified, Some("w"), &mods, &frame, sb, &[]);
        assert_eq!(cm.cursor.1, 10); // '-'

        cm.handle_key(Key::Unidentified, Some("w"), &mods, &frame, sb, &[]);
        assert_eq!(cm.cursor.1, 13); // 'b'

        cm.handle_key(Key::Unidentified, Some("f"), &mods, &frame, sb, &[]);
        cm.handle_key(Key::Unidentified, Some("("), &mods, &frame, sb, &[]);
        assert_eq!(cm.cursor.1, 16); // '('

        cm.handle_key(Key::Unidentified, Some("b"), &mods, &frame, sb, &[]);
        assert_eq!(cm.cursor.1, 13); // 'b'
    }

    #[test]
    fn copy_mode_and_flash_stay_clamped_within_single_pane_after_split_resize() {
        let wide_frame = frame_from_lines(&["left pane text and right edge target"], 40);
        let wide_sb = WireScrollbar {
            total: 5,
            offset: 4,
            len: 1,
        };
        let mods = InputMods::default();
        let mut cm =
            CopyMode::enter_with_flash(PaneId(42), &wide_frame, wide_sb, FlashScope::Pane, &[]);
        cm.cursor = (4, 38);
        cm.visual = Some(VisualSelection::new((4, 35), SelectionMode::Char));
        cm.handle_key(Key::KeyE, Some("e"), &mods, &wide_frame, wide_sb, &[]);

        // Simulate splitting the pane in half (40 cols -> 18 cols).
        let narrow_frame = frame_from_lines(&["left pane text and"], 18);
        let narrow_sb = WireScrollbar {
            total: 3,
            offset: 2,
            len: 1,
        };
        cm.on_frame_updated(&narrow_frame, narrow_sb, &[]);

        assert_eq!(cm.pane, PaneId(42));
        assert!(cm.cursor.0 <= 2);
        assert!(cm.cursor.1 <= 17);
        let vis = cm.visual.unwrap();
        assert!(vis.anchor.0 <= 2);
        assert!(vis.anchor.1 <= 17);

        let flash = cm.flash.as_ref().unwrap();
        assert!(!flash.targets.is_empty());
        for t in &flash.targets {
            assert!(t.row < narrow_frame.rows);
            assert!(t.start_col <= t.end_col && t.end_col < narrow_frame.cols);
            assert!(t.label_col < narrow_frame.cols);
        }
    }

    /// Two panes side by side, each showing one URL; `PaneId(1)` is the one with focus.
    fn two_panes_with_a_url_each() -> (Frame, Frame, WireScrollbar) {
        let sb = WireScrollbar {
            total: 1,
            offset: 0,
            len: 1,
        };
        (
            frame_from_lines(&["visit https://example.org/a now"], 40),
            frame_from_lines(&["other https://example.org/b"], 40),
            sb,
        )
    }

    #[test]
    fn pane_scoped_hints_ignore_the_other_panes() {
        let (here, there, sb) = two_panes_with_a_url_each();
        let peers = [FlashView::at_cursor(PaneId(2), &there)];
        let mut cm = CopyMode::enter_with_hints(
            PaneId(1),
            &here,
            sb,
            FlashScope::Pane,
            &peers,
            HintAction::Yank,
        );
        let hints = cm.flash.as_ref().unwrap();
        assert!(!cm.flash_spans_window());
        assert_eq!(hints.targets.len(), 1);
        assert_eq!(hints.targets[0].text, "https://example.org/a");

        let lbl = hints.targets[0].label.clone();
        let cmd = cm.handle_key(
            Key::Unidentified,
            Some(&lbl),
            &InputMods::default(),
            &here,
            sb,
            &peers,
        );
        assert_eq!(
            cmd,
            CopyCommand::HintYank("https://example.org/a".to_string())
        );
    }

    #[test]
    fn window_scoped_hints_label_the_other_panes_and_hand_their_picks_to_the_app() {
        let (here, there, sb) = two_panes_with_a_url_each();
        let peers = [FlashView::at_cursor(PaneId(2), &there)];
        let mut cm = CopyMode::enter_with_hints(
            PaneId(1),
            &here,
            sb,
            FlashScope::Window,
            &peers,
            HintAction::Yank,
        );
        assert!(cm.flash_spans_window());
        let hints = cm.flash.as_ref().unwrap();
        // This pane's target comes first, so it keeps the label it has in a pane-scoped session.
        let found: Vec<(PaneId, &str, &str)> = hints
            .targets
            .iter()
            .map(|t| (t.pane, t.label.as_str(), t.text.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (PaneId(1), "a", "https://example.org/a"),
                (PaneId(2), "s", "https://example.org/b"),
            ]
        );

        let cmd = cm.handle_key(
            Key::Unidentified,
            Some("s"),
            &InputMods::default(),
            &here,
            sb,
            &peers,
        );
        match cmd {
            CopyCommand::PickInPane { target, mode } => {
                assert_eq!(target.pane, PaneId(2));
                assert_eq!(target.text, "https://example.org/b");
                assert_eq!(
                    mode,
                    FlashMode::Hints {
                        action: HintAction::Yank
                    }
                );
            }
            other => panic!("expected PickInPane, got {other:?}"),
        }
        assert!(cm.flash.is_none());
    }

    #[test]
    fn p_hands_over_the_selection_or_the_cursor_line_for_pasting_back() {
        let frame = frame_from_lines(&["first line", "second line"], 20);
        let sb = WireScrollbar {
            total: 2,
            offset: 0,
            len: 2,
        };
        let mods = InputMods::default();

        // No selection: the line under the cursor, as `y` would take.
        let mut cm = CopyMode::enter_at(PaneId(1), (1, 3));
        assert_eq!(
            cm.handle_key(Key::KeyP, Some("p"), &mods, &frame, sb, &[]),
            CopyCommand::PasteBackLocal("second line".to_string())
        );

        // A selection: exactly that text.
        let mut cm = CopyMode::enter_at(PaneId(1), (0, 0));
        cm.handle_key(Key::KeyV, Some("v"), &mods, &frame, sb, &[]);
        for _ in 0..4 {
            cm.handle_key(Key::KeyL, Some("l"), &mods, &frame, sb, &[]);
        }
        assert_eq!(
            cm.handle_key(Key::KeyP, Some("p"), &mods, &frame, sb, &[]),
            CopyCommand::PasteBackLocal("first".to_string())
        );
    }

    #[test]
    fn flash_started_inside_copy_mode_stays_in_its_pane() {
        let (here, there, sb) = two_panes_with_a_url_each();
        let peers = [FlashView::at_cursor(PaneId(2), &there)];
        let mods = InputMods::default();
        let mut cm = CopyMode::enter(PaneId(1), &here, sb);
        cm.handle_key(Key::KeyS, Some("s"), &mods, &here, sb, &peers);
        for ch in ["o", "r", "g"] {
            cm.handle_key(Key::Unidentified, Some(ch), &mods, &here, sb, &peers);
        }
        let flash = cm.flash.as_ref().unwrap();
        assert!(!cm.flash_spans_window());
        assert_eq!(flash.targets.len(), 1);
        assert_eq!(flash.targets[0].pane, PaneId(1));
    }

    #[test]
    fn osc8_hyperlink_hint_routes_through_server_resolution_and_selects_locally() {
        let mut frame = frame_from_lines(&["see [issue #7] here"], 30);
        for c in 4..=13 {
            frame.cells[c].set_has_hyperlink(true);
        }
        frame.refresh_row_metadata();
        let sb = WireScrollbar {
            total: 1,
            offset: 0,
            len: 1,
        };
        let mut cm = CopyMode::enter_with_hints(
            PaneId(2),
            &frame,
            sb,
            FlashScope::Pane,
            &[],
            HintAction::Yank,
        );
        // Tab twice: Yank -> Paste -> Open.
        assert_eq!(
            cm.handle_key(Key::Tab, None, &InputMods::default(), &frame, sb, &[]),
            CopyCommand::Redraw
        );
        assert_eq!(
            cm.handle_key(Key::Tab, None, &InputMods::default(), &frame, sb, &[]),
            CopyCommand::Redraw
        );
        let lbl = cm.flash.as_ref().unwrap().targets[0].label.clone();
        let cmd = cm.handle_key(
            Key::Unidentified,
            Some(&lbl),
            &InputMods::default(),
            &frame,
            sb,
            &[],
        );
        assert_eq!(
            cmd,
            CopyCommand::HintHyperlink {
                row: 0,
                col: 4,
                action: HintAction::Open,
                fallback: "[issue #7]".to_string(),
            }
        );

        // In `Select` mode, picking an OSC 8 hint selects the visible span directly.
        let mut cm_sel = CopyMode::enter_with_hints(
            PaneId(2),
            &frame,
            sb,
            FlashScope::Pane,
            &[],
            HintAction::Select,
        );
        let lbl = cm_sel.flash.as_ref().unwrap().targets[0].label.clone();
        assert_eq!(
            cm_sel.handle_key(
                Key::Unidentified,
                Some(&lbl),
                &InputMods::default(),
                &frame,
                sb,
                &[],
            ),
            CopyCommand::Redraw
        );
        assert_eq!(cm_sel.visual.unwrap().anchor, (0, 4));
        assert_eq!(cm_sel.cursor, (0, 13));
    }

    #[test]
    fn copy_mode_y_and_o_query_and_select_osc133_command_output() {
        let frame = frame_from_lines(&["$ ls", "alpha", "beta", "$ "], 20);
        let sb = WireScrollbar {
            total: 4,
            offset: 0,
            len: 4,
        };
        let mods = InputMods::default();
        let mut cm = CopyMode::enter(PaneId(7), &frame, sb);
        cm.cursor = (3, 2);

        assert_eq!(
            cm.handle_key(Key::KeyY, Some("Y"), &mods, &frame, sb, &[]),
            CopyCommand::YankCommandOutput { at_row: Some(3) }
        );
        assert_eq!(
            cm.handle_key(Key::KeyO, Some("O"), &mods, &frame, sb, &[]),
            CopyCommand::SelectCommandOutput { at_row: Some(3) }
        );
        assert_eq!(
            cm.handle_key(Key::KeyA, Some("a"), &mods, &frame, sb, &[]),
            CopyCommand::SendCommandOutput { at_row: Some(3) }
        );

        let sel_cmd = cm.select_line_range(1, 2, &frame, sb);
        assert_eq!(sel_cmd, CopyCommand::Redraw);
        assert_eq!(
            cm.visual,
            Some(VisualSelection::new((1, 0), SelectionMode::Line))
        );
        assert_eq!(cm.cursor, (2, 19));
        assert_eq!(cm.visual_row_span(&frame, sb, 0), None);
        assert_eq!(cm.visual_row_span(&frame, sb, 1), Some((0, 19)));
        assert_eq!(cm.visual_row_span(&frame, sb, 2), Some((0, 19)));
        assert_eq!(cm.visual_row_span(&frame, sb, 3), None);
    }

    #[test]
    fn mouse_word_and_line_selection_in_copy_mode_expand_and_yank() {
        let frame = frame_from_lines(&["open /home/u/iskra now", "second line"], 30);
        let sb = WireScrollbar {
            total: 10,
            offset: 8,
            len: 2,
        };
        let mut cm = CopyMode::enter_at(PaneId(3), (8, 12));
        cm.start_mouse_selection((8, 12), (8, 12), SelectionMode::Word, &frame, sb);
        assert_eq!(cm.visual_row_span(&frame, sb, 0), Some((5, 17)));
        assert_eq!(
            cm.yank_or_redraw(&frame, sb),
            CopyCommand::YankLocal("/home/u/iskra".to_string())
        );

        // Extending across scrollback preserves the word bounds of both endpoints.
        let scrolled_sb = WireScrollbar {
            total: 10,
            offset: 9,
            len: 2,
        };
        let scrolled_frame = frame_from_lines(&["second line", "third"], 30);
        cm.cursor = (9, 2);
        assert_eq!(
            cm.yank_or_redraw(&scrolled_frame, scrolled_sb),
            CopyCommand::YankRange {
                start_row: 8,
                start_col: 5,
                end_row: 9,
                end_col: 5,
                mode: WireSelectionMode::Char,
            }
        );

        // Triple-click line selection yanks full trimmed line.
        cm.start_mouse_selection((8, 12), (8, 12), SelectionMode::Line, &frame, sb);
        assert_eq!(cm.visual_row_span(&frame, sb, 0), Some((0, 29)));
        assert_eq!(
            cm.yank_or_redraw(&frame, sb),
            CopyCommand::YankLocal("open /home/u/iskra now".to_string())
        );
    }
}
