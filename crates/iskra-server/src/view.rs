//! One client's scrolled view of a pane (ADR-0027).
//!
//! A client that follows a pane is sent the pane's live frames: built once for all followers and
//! diffed against the pane's shared [`RowShadow`]. A client that scrolled into history is sent
//! frames of its own instead, built from the rows under its view and diffed against the rows
//! that one client holds. The terminal's own viewport stays on the active area.

use iskra_vt::{CursorState, DirtyFrame, MarkId, Rgb, Scrollbar, Terminal};

use crate::commands::SentTimes;
use crate::kitty::PaneKitty;
use crate::rowcopy::RowShadow;

/// Where a view is after the terminal changed under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewPlace {
    /// On the rows it was on. History rows do not change, so the client has them unless the view
    /// reaches into the active area, or did when they were sent (`rows_can_differ`).
    Kept { rows_can_differ: bool },
    /// Its rows were discarded with the scrollback above them: it is at the top of what is
    /// left, on other rows.
    Moved,
    /// There is no history left above the active area to be in (alternate screen, cleared
    /// scrollback, or the active area caught up with it). Never a held view, which shows the
    /// live screen then.
    Gone,
}

/// Whether a client holds its view where it is (`ClientMsg::HoldView`, sent while copy mode is
/// open), and where the client goes when it lets go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hold {
    /// Not held: the client follows the pane again once the view reaches the bottom.
    Free,
    /// Held on rows the client scrolled to. Let go, the view stays there.
    Scrolled,
    /// Held from the bottom, where the client was or went back to while holding. Output that
    /// arrives since moves the bottom away from the view, not the view. Let go, the client
    /// follows the pane again.
    FromBottom,
}

/// The part of the last frame sent for a view that is not rows.
struct SentHeader {
    cols: u16,
    rows: u16,
    default_fg: Rgb,
    default_bg: Rgb,
    cursor: Option<CursorState>,
    top: u64,
    total: u64,
    kitty_flags: u8,
    mouse_tracking: bool,
    title: String,
}

/// A client's own position in a pane's scrollback, and what that client was last sent for it.
pub(crate) struct ScrolledView {
    /// Follows the view's top row through output, scrollback pruning and reflow. `None` when the
    /// terminal has no marks left: the view then stays on a row number, and drifts when pruning
    /// shifts the rows.
    mark: Option<MarkId>,
    /// Absolute screen row of the view's top when it was last placed.
    top_row: u64,
    /// How far the rows have moved that the client was not told of
    /// (`WireFrameUpdate::rows_moved`).
    moved: i64,
    /// Whether the rows the client was last sent reached into the active area. Those can have
    /// changed after that and before they became history.
    sent_live_rows: bool,
    /// Whether `mark` is on the alternate screen. A mark is lost when the terminal switches
    /// screens as well as when its row is discarded.
    alternate: bool,
    /// The rows the client holds for the pane.
    pub(crate) shadow: RowShadow,
    /// The Kitty placements the client holds for the pane.
    pub(crate) kitty: PaneKitty,
    /// The command times the client holds for the pane.
    pub(crate) times: SentTimes,
    pub(crate) hold: Hold,
    sent: Option<SentHeader>,
}

impl ScrolledView {
    /// A view with its top on the absolute screen row `top`, for a client that holds the rows
    /// in `shadow`, the placements in `kitty` and the command times in `times`.
    pub(crate) fn new(
        term: &mut Terminal,
        top: u64,
        shadow: RowShadow,
        kitty: PaneKitty,
        times: SentTimes,
    ) -> Self {
        Self {
            mark: term.mark_screen_row(top),
            top_row: top,
            moved: 0,
            sent_live_rows: true,
            alternate: term.is_alternate_screen(),
            shadow,
            kitty,
            times,
            hold: Hold::Free,
            sent: None,
        }
    }

    /// Put the view's top on the absolute screen row `top`.
    pub(crate) fn set_top(&mut self, term: &mut Terminal, top: u64) {
        self.moved = self.unseen_move(term);
        self.release(term);
        self.mark = term.mark_screen_row(top);
        self.top_row = top;
        self.alternate = term.is_alternate_screen();
    }

    /// Stop tracking the view's row. Call before dropping the view while its terminal lives.
    pub(crate) fn release(&mut self, term: &mut Terminal) {
        term.forget_search();
        if let Some(mark) = self.mark.take() {
            term.release_mark(mark);
        }
    }

    /// How far the rows have moved from where the client knows them.
    pub(crate) fn unseen_move(&self, term: &Terminal) -> i64 {
        let row = self.mark.and_then(|m| term.mark_row(m));
        self.moved + row.map_or(0, |row| row.wrapping_sub(self.top_row) as i64)
    }

    /// [`Self::unseen_move`] as of the last [`Self::place`], for a frame about to be sent.
    pub(crate) fn take_moved(&mut self) -> i64 {
        std::mem::take(&mut self.moved)
    }

    /// The rows under the view, placed just now, are about to be sent.
    pub(crate) fn sends_rows(&mut self, term: &Terminal) {
        let sb = term.scrollbar();
        self.sent_live_rows = self.top_row + sb.len > sb.total.saturating_sub(sb.len);
    }

    /// Absolute screen row of the view's top right now.
    pub(crate) fn top(&self, term: &Terminal) -> u64 {
        self.mark
            .and_then(|m| term.mark_row(m))
            .unwrap_or(self.top_row)
    }

    /// Absolute screen row of the view's top right now, or `None` if its tracked mark was
    /// evicted or the terminal switched screens before the view could be refreshed.
    pub(crate) fn top_for_query(&self, term: &Terminal) -> Option<u64> {
        match self.mark {
            Some(m) => term.mark_row(m),
            None => (self.alternate == term.is_alternate_screen()).then_some(self.top_row),
        }
    }

    /// Find the view again after the terminal changed. A held view that has no history left
    /// to be in, is on the other screen now, or ended up below the top of the active area (the
    /// screen grew taller) is put on the live screen.
    pub(crate) fn place(&mut self, term: &mut Terminal) -> ViewPlace {
        let sb = term.scrollbar();
        let bottom = sb.total.saturating_sub(sb.len);
        let switched = self.alternate != term.is_alternate_screen();
        let mut moved = false;
        if switched {
            self.release(term);
            self.top_row = bottom;
            moved = true;
        } else if let Some(mark) = self.mark {
            match term.mark_row(mark) {
                Some(row) => {
                    self.moved = self.unseen_move(term);
                    self.top_row = row;
                }
                None => {
                    self.release(term);
                    // Rows discarded from under the view leave it at the top of what is left.
                    self.top_row = 0;
                    moved = true;
                }
            }
        } else {
            // If mark creation previously failed because the mark table was saturated, retry now.
            self.mark = term.mark_screen_row(self.top_row);
        }
        if self.hold == Hold::Free && self.top_row >= bottom {
            return ViewPlace::Gone;
        }
        if self.top_row > bottom {
            self.set_top(term, bottom);
            return ViewPlace::Moved;
        }
        if moved {
            self.set_top(term, self.top_row);
            return ViewPlace::Moved;
        }
        ViewPlace::Kept {
            rows_can_differ: self.sent_live_rows || self.top_row + sb.len > bottom,
        }
    }

    /// Whether `frame` carries the exact same header/cursor metadata that was last sent.
    pub(crate) fn header_matches(
        &self,
        frame: &DirtyFrame,
        scrollbar: Scrollbar,
        kitty_flags: u8,
        mouse_tracking: bool,
        title: &str,
    ) -> bool {
        self.sent.as_ref().is_some_and(|sent| {
            self.moved == 0
                && sent.cols == frame.cols
                && sent.rows == frame.rows
                && sent.default_fg == frame.default_fg
                && sent.default_bg == frame.default_bg
                && sent.cursor == frame.cursor
                && sent.top == scrollbar.offset
                && sent.total == scrollbar.total
                && sent.kitty_flags == kitty_flags
                && sent.mouse_tracking == mouse_tracking
                && sent.title == title
        })
    }

    /// Record `frame`, a frame of rows about to be sent for this view.
    pub(crate) fn sent_rows(
        &mut self,
        frame: &DirtyFrame,
        scrollbar: Scrollbar,
        kitty_flags: u8,
        mouse_tracking: bool,
        title: &str,
    ) {
        self.sent = Some(SentHeader {
            cols: frame.cols,
            rows: frame.rows,
            default_fg: frame.default_fg,
            default_bg: frame.default_bg,
            cursor: frame.cursor,
            top: scrollbar.offset,
            total: scrollbar.total,
            kitty_flags,
            mouse_tracking,
            title: title.to_string(),
        });
    }

    /// A frame without rows for a view whose rows did not change, when what else a frame
    /// carries did: the scrollbar (`total` rows, with the view's top where it is now) or the
    /// pane's keyboard flags, mouse tracking or title. `None` when the client is up to date, or
    /// was never sent rows to add a header to.
    pub(crate) fn header_update(
        &mut self,
        total: u64,
        kitty_flags: u8,
        mouse_tracking: bool,
        title: &str,
    ) -> Option<(DirtyFrame, Scrollbar)> {
        let top = self.top_row;
        let sent = self.sent.as_mut()?;
        if self.moved == 0
            && sent.top == top
            && sent.total == total
            && sent.kitty_flags == kitty_flags
            && sent.mouse_tracking == mouse_tracking
            && sent.title == title
        {
            return None;
        }
        sent.top = top;
        sent.total = total;
        sent.kitty_flags = kitty_flags;
        sent.mouse_tracking = mouse_tracking;
        if sent.title != title {
            sent.title.clear();
            sent.title.push_str(title);
        }
        Some((
            DirtyFrame {
                cols: sent.cols,
                rows: sent.rows,
                default_fg: sent.default_fg,
                default_bg: sent.default_bg,
                // The cursor is in the active area, which this view does not reach.
                cursor: None,
                full: false,
                row_copies: Vec::new(),
                dirty_rows: Vec::new(),
            },
            Scrollbar {
                total,
                offset: top,
                len: u64::from(sent.rows),
            },
        ))
    }
}
