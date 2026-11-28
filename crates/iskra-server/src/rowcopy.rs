//! Scroll reuse: ship scrolled rows as `(dst, src)` copies instead of re-encoding them.
//!
//! `libghostty-vt` marks every row that moved during a scroll as dirty, so a one-line scroll of a
//! full screen would otherwise re-extract, re-encode, re-send, re-decode and re-hash every row.
//! [`RowShadow`] remembers the rows each pane last published (the state every attached client
//! holds), finds the dominant scroll delta among the new dirty rows, and replaces dirty rows that
//! are byte-identical to an old row shifted by that delta with [`DirtyFrame::row_copies`].
//!
//! `libghostty-vt` reports scrolls as a *full* redraw. When the full redraw was not forced (attach,
//! resize, resync) and the shadow knows every row, it is downgraded to a partial update containing
//! every row (equivalent for the receiver) so the scrolled rows can still be turned into copies.
//!
//! Only one delta is used per update, and copies are ordered (ascending destination when content
//! moves up, descending when it moves down) so the receiver can apply them in place: a copy never
//! reads a row an earlier copy already overwrote.

use std::collections::HashMap;

use iskra_vt::{Cell, DirtyFrame, hash_row_cells};

/// Old rows sharing a hash with more than this many others are ambiguous (blank lines, rulers)
/// and do not vote for a scroll delta.
const MAX_HASH_DUPLICATES: u8 = 2;

/// Minimum number of dirty rows agreeing on a delta before copies are emitted.
const MIN_DELTA_VOTES: u32 = 2;

#[derive(Debug, Default)]
pub struct RowShadow {
    cols: u16,
    /// Last published cells per row (`Vec::new()` = unknown; never matches a real row).
    rows: Vec<Vec<Cell>>,
    /// [`hash_row_cells`] of `rows` (prefilter only; equality is always checked exactly).
    hashes: Vec<u64>,
    /// Per-update scratch: old-row index by hash, with a duplicate counter.
    index: HashMap<u64, (u16, u8)>,
    /// Per-update scratch: hashes of the new dirty rows, parallel to `dirty_rows`.
    new_hashes: Vec<u64>,
}

impl RowShadow {
    /// Rewrite `dirty` so rows reproducible from the previously published state become
    /// `row_copies`, then record the published result as the new shadow.
    ///
    /// `forced_full` marks a full snapshot requested by the server (a receiver may hold no prior
    /// state), which is never downgraded.
    pub fn apply(&mut self, dirty: &mut DirtyFrame, forced_full: bool) {
        dirty.row_copies.clear();
        let rows = dirty.rows as usize;
        let resized = self.cols != dirty.cols || self.rows.len() != rows;
        if dirty.full
            && !forced_full
            && !resized
            && dirty.dirty_rows.len() == rows
            && self.rows.iter().all(|r| !r.is_empty())
        {
            dirty.full = false;
        }
        if resized || dirty.full {
            self.cols = dirty.cols;
            self.rows.clear();
            self.rows.resize_with(rows, Vec::new);
            self.hashes.clear();
            self.hashes.resize(rows, 0);
        }
        if dirty.dirty_rows.is_empty() {
            return;
        }

        self.new_hashes.clear();
        self.new_hashes.extend(
            dirty
                .dirty_rows
                .iter()
                .map(|(_, cells)| hash_row_cells(cells)),
        );

        let copies = if dirty.full || resized {
            Vec::new()
        } else {
            self.plan_copies(dirty)
        };

        // Commit copies first (same in-place order as the receiver), then the encoded rows.
        for &(dst, src) in &copies {
            let (dst, src) = (dst as usize, src as usize);
            let row = self.rows[src].clone();
            self.rows[dst] = row;
            self.hashes[dst] = self.hashes[src];
        }
        for ((y, cells), &h) in dirty.dirty_rows.iter().zip(&self.new_hashes) {
            let y = *y as usize;
            if y < rows {
                self.rows[y].clone_from(cells);
                self.hashes[y] = h;
            }
        }
        dirty.row_copies = copies;
    }

    /// Forget the published state (e.g. after a full frame went to only some clients), so no
    /// copies are planned and the next library full redraw is shipped as a real full frame.
    pub fn invalidate(&mut self) {
        self.rows.iter_mut().for_each(Vec::clear);
    }

    /// Pick the dominant scroll delta and move matching rows out of `dirty.dirty_rows`.
    fn plan_copies(&mut self, dirty: &mut DirtyFrame) -> Vec<(u16, u16)> {
        if dirty.dirty_rows.len() < MIN_DELTA_VOTES as usize {
            return Vec::new();
        }
        let rows = self.rows.len();
        self.index.clear();
        for (i, (row, &h)) in self.rows.iter().zip(&self.hashes).enumerate() {
            if row.is_empty() {
                continue;
            }
            self.index
                .entry(h)
                .and_modify(|(_, dups)| *dups = dups.saturating_add(1))
                .or_insert((i as u16, 0));
        }

        // Vote: delta = src - dst for every dirty row with an unambiguous old match elsewhere.
        let mut votes: Vec<(i32, u32)> = Vec::new();
        for ((y, _), h) in dirty.dirty_rows.iter().zip(&self.new_hashes) {
            let Some(&(src, dups)) = self.index.get(h) else {
                continue;
            };
            if dups > MAX_HASH_DUPLICATES || src == *y {
                continue;
            }
            let delta = i32::from(src) - i32::from(*y);
            match votes.iter_mut().find(|(d, _)| *d == delta) {
                Some((_, n)) => *n += 1,
                None => votes.push((delta, 1)),
            }
        }
        let Some(&(delta, n)) = votes.iter().max_by_key(|(_, n)| *n) else {
            return Vec::new();
        };
        if n < MIN_DELTA_VOTES {
            return Vec::new();
        }

        // Every dirty row whose shifted old row is identical becomes a copy (including repeated
        // rows such as blanks that were too ambiguous to vote).
        let mut copies = Vec::new();
        let mut kept_hashes = Vec::with_capacity(self.new_hashes.len());
        let old_rows = &self.rows;
        let old_hashes = &self.hashes;
        let new_hashes = &self.new_hashes;
        let mut i = 0;
        dirty.dirty_rows.retain(|(y, cells)| {
            let h = new_hashes[i];
            i += 1;
            let src = i32::from(*y) + delta;
            let copy = (0..rows as i32).contains(&src) && {
                let src = src as usize;
                old_hashes[src] == h && old_rows[src] == *cells
            };
            if copy {
                copies.push((*y, src as u16));
            } else {
                kept_hashes.push(h);
            }
            !copy
        });
        self.new_hashes = kept_hashes;
        if delta > 0 {
            copies.sort_unstable_by_key(|&(dst, _)| dst);
        } else {
            copies.sort_unstable_by_key(|&(dst, _)| std::cmp::Reverse(dst));
        }
        copies
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_vt::{Frame, Rgb};

    const FG: Rgb = Rgb::new(200, 200, 200);
    const BG: Rgb = Rgb::new(0, 0, 0);
    const COLS: u16 = 6;

    fn row(text: &str) -> Vec<Cell> {
        let mut cells: Vec<Cell> = text
            .chars()
            .map(|ch| {
                let mut c = Cell::blank(FG, BG, false);
                c.text = ch.to_string().as_str().into();
                c
            })
            .collect();
        cells.resize(COLS as usize, Cell::blank(FG, BG, false));
        cells
    }

    fn frame(full: bool, rows: &[(u16, &str)]) -> DirtyFrame {
        DirtyFrame {
            cols: COLS,
            rows: 5,
            default_fg: FG,
            default_bg: BG,
            cursor: None,
            full,
            row_copies: Vec::new(),
            dirty_rows: rows.iter().map(|&(y, t)| (y, row(t))).collect(),
        }
    }

    fn screen(lines: [&str; 5]) -> Vec<(u16, &str)> {
        lines
            .iter()
            .enumerate()
            .map(|(i, t)| (i as u16, *t))
            .collect()
    }

    /// Feed `updates` through a shadow and a receiving `Frame`; returns the frame and the copies
    /// emitted by the last update.
    fn run(updates: Vec<DirtyFrame>) -> (Frame, Vec<(u16, u16)>, usize) {
        let mut shadow = RowShadow::default();
        let mut recv = Frame::blank(COLS, 5, FG, BG);
        let mut last = (Vec::new(), 0);
        for mut upd in updates {
            shadow.apply(&mut upd, false);
            last = (upd.row_copies.clone(), upd.dirty_rows.len());
            recv.apply_dirty_rows(upd);
        }
        (recv, last.0, last.1)
    }

    fn text(f: &Frame) -> Vec<String> {
        (0..f.rows as usize)
            .map(|r| {
                f.cells[r * COLS as usize..(r + 1) * COLS as usize]
                    .iter()
                    .map(|c| c.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn scroll_up_becomes_copies_and_reconstructs_exactly() {
        let a = frame(true, &screen(["one", "two", "three", "four", "five"]));
        // Content scrolled up by one: every row is dirty, only the bottom one is new.
        let b = frame(false, &screen(["two", "three", "four", "five", "six"]));
        let (recv, copies, encoded) = run(vec![a, b]);
        assert_eq!(copies, vec![(0, 1), (1, 2), (2, 3), (3, 4)]);
        assert_eq!(encoded, 1);
        assert_eq!(text(&recv), ["two", "three", "four", "five", "six"]);
    }

    #[test]
    fn scroll_down_orders_copies_descending() {
        let a = frame(true, &screen(["one", "two", "three", "four", "five"]));
        let b = frame(false, &screen(["zero", "one", "two", "three", "four"]));
        let (recv, copies, encoded) = run(vec![a, b]);
        assert_eq!(copies, vec![(4, 3), (3, 2), (2, 1), (1, 0)]);
        assert_eq!(encoded, 1);
        assert_eq!(text(&recv), ["zero", "one", "two", "three", "four"]);
    }

    #[test]
    fn consecutive_scrolls_track_shadow() {
        let a = frame(true, &screen(["a", "b", "c", "d", "e"]));
        let b = frame(false, &screen(["b", "c", "d", "e", "f"]));
        let c = frame(false, &screen(["d", "e", "f", "g", "h"]));
        let (recv, copies, encoded) = run(vec![a, b, c]);
        assert_eq!(copies, vec![(0, 2), (1, 3), (2, 4)]);
        assert_eq!(encoded, 2);
        assert_eq!(text(&recv), ["d", "e", "f", "g", "h"]);
    }

    #[test]
    fn no_copies_without_a_prior_full_frame_or_for_unrelated_edits() {
        // Shadow unknown: partial update before any full frame.
        let (_, copies, _) = run(vec![frame(false, &[(0, "x"), (1, "y")])]);
        assert!(copies.is_empty());
        // Single dirty row (typing) never triggers copy planning.
        let a = frame(true, &screen(["a", "b", "c", "d", "e"]));
        let (_, copies, encoded) = run(vec![a, frame(false, &[(1, "a")])]);
        assert!(copies.is_empty());
        assert_eq!(encoded, 1);
    }

    #[test]
    fn hash_collision_or_style_change_falls_back_to_encoding() {
        let a = frame(true, &screen(["a", "b", "c", "d", "e"]));
        let mut b = frame(false, &screen(["b", "c", "d", "e", "f"]));
        // Same text as old row 2 ("c"), but a different background: must not be copied.
        b.dirty_rows[1].1[0].has_explicit_bg = true;
        b.dirty_rows[1].1[0].bg = Rgb::new(9, 9, 9);
        let (recv, copies, encoded) = run(vec![a, b]);
        assert_eq!(copies, vec![(0, 1), (2, 3), (3, 4)]);
        assert_eq!(encoded, 2);
        assert_eq!(text(&recv), ["b", "c", "d", "e", "f"]);
        assert!(recv.cells[COLS as usize].has_explicit_bg);
    }

    /// Real `libghostty-vt` scrolls: the receiver rebuilt from copies + encoded rows must match
    /// a fresh full snapshot, and a one-line scroll must be shipped mostly as copies.
    #[test]
    fn real_terminal_scroll_reconstructs_and_reuses_rows() {
        use iskra_vt::Terminal;
        let (cols, rows) = (40u16, 12u16);
        let mut term = Terminal::new(cols, rows, 8, 16).expect("terminal");
        let mut shadow = RowShadow::default();
        let mut recv = Frame::blank(cols, rows, FG, BG);
        let mut send = |term: &mut Terminal, recv: &mut Frame, force: bool| {
            let mut d = term.snapshot_dirty(force).expect("dirty");
            shadow.apply(&mut d, force);
            let stats = (d.full, d.row_copies.len(), d.dirty_rows.len());
            recv.apply_dirty_rows(d);
            stats
        };
        for i in 0..rows {
            term.vt_write(format!("\x1b[3{}mline {i}\x1b[0m\r\n", i % 8).as_bytes());
        }
        send(&mut term, &mut recv, true);
        let mut reused = 0;
        for i in rows..rows + 30 {
            // Mix single-line and multi-line scrolls.
            let n = 1 + (i as usize % 3);
            for k in 0..n {
                term.vt_write(format!("\x1b[1mline {i}.{k}\x1b[0m\r\n").as_bytes());
            }
            let (full, copies, _) = send(&mut term, &mut recv, false);
            assert!(!full, "unforced full redraw was not downgraded");
            reused += copies;
            let truth = term.snapshot_frame();
            assert_eq!(recv.cells, truth.cells, "mismatch after scroll {i}");
            assert_eq!(recv.row_hashes, truth.row_hashes);
        }
        assert!(
            reused > 30 * (rows as usize - 4),
            "too few copies: {reused}"
        );
    }

    #[test]
    fn library_full_redraw_is_downgraded_but_forced_full_is_not() {
        let a = || frame(true, &screen(["a", "b", "c", "d", "e"]));
        let b = || frame(true, &screen(["b", "c", "d", "e", "f"]));
        // Unforced full (library scroll) -> partial with copies.
        let (recv, copies, encoded) = run(vec![a(), b()]);
        assert_eq!(copies.len(), 4);
        assert_eq!(encoded, 1);
        assert_eq!(text(&recv), ["b", "c", "d", "e", "f"]);

        // Forced full is shipped as-is and resets the shadow.
        let mut shadow = RowShadow::default();
        let mut first = a();
        shadow.apply(&mut first, false);
        let mut forced = b();
        shadow.apply(&mut forced, true);
        assert!(forced.full && forced.row_copies.is_empty());
        assert_eq!(forced.dirty_rows.len(), 5);

        // After invalidation the next library full redraw stays full.
        shadow.invalidate();
        let mut next = a();
        shadow.apply(&mut next, false);
        assert!(next.full && next.row_copies.is_empty());
    }
}
