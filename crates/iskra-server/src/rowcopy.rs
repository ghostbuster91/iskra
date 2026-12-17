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
use std::hash::{BuildHasher, Hasher};

use iskra_vt::{Cell, DirtyFrame, hash_row_cells};

/// Identity hasher for `u64` keys that are already 64-bit hashes (`hash_row_cells`), avoiding
/// SipHash-1-3 overhead on every full/scroll frame.
#[derive(Debug, Default, Clone, Copy)]
struct IdentityHashBuilder;

#[derive(Default)]
struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(5) ^ u64::from(b);
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

impl BuildHasher for IdentityHashBuilder {
    type Hasher = IdentityHasher;
    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        IdentityHasher(0)
    }
}

/// Old rows sharing a hash with more than this many others are ambiguous (blank lines, rulers)
/// and do not vote for a scroll delta.
const MAX_HASH_DUPLICATES: u8 = 2;

/// Minimum number of dirty rows agreeing on a delta before copies are emitted.
const MIN_DELTA_VOTES: u32 = 2;

/// Below this many dirty rows, scan `self.hashes` linearly instead of clearing and rebuilding the
/// full-viewport `HashMap` on every sparse update (e.g., cursor move + statusline edit).
const LINEAR_SCAN_MAX_DIRTY: usize = 8;

#[derive(Debug, Default)]
pub struct RowShadow {
    cols: u16,
    /// Last published cells per row (`Vec::new()` = unknown; never matches a real row).
    rows: Vec<Vec<Cell>>,
    /// [`hash_row_cells`] of `rows` (prefilter only; equality is always checked exactly).
    hashes: Vec<u64>,
    /// Per-update scratch: old-row index by hash, with a duplicate counter.
    index: HashMap<u64, (u16, u8), IdentityHashBuilder>,
    /// Per-update scratch: hashes of the new dirty rows, parallel to `dirty_rows`.
    new_hashes: Vec<u64>,
    /// Per-update scratch: delta vote counts `(delta, count)`.
    votes: Vec<(i32, u32)>,
    /// Per-update scratch: hashes of dirty rows retained after extracting copies.
    kept_hashes: Vec<u64>,
}

impl RowShadow {
    /// A shadow of the same published rows, for one receiver that holds them and is sent
    /// updates of its own from here on (a client leaving the pane's shared frames for a
    /// scrolled view).
    pub fn fork(&self) -> Self {
        Self {
            cols: self.cols,
            rows: self.rows.clone(),
            hashes: self.hashes.clone(),
            ..Self::default()
        }
    }

    /// The published rows as an update that carries every one of them, under `header` (a frame
    /// without rows): what a receiver that holds other rows is sent to hold these, once its own
    /// shadow has planned it. `None` unless every row is known at `header`'s size.
    pub fn published(&self, header: DirtyFrame) -> Option<DirtyFrame> {
        let complete = self.cols == header.cols
            && self.rows.len() == usize::from(header.rows)
            && self.rows.iter().all(|r| !r.is_empty());
        complete.then(|| DirtyFrame {
            full: false,
            row_copies: Vec::new(),
            dirty_rows: (0u16..).zip(self.rows.iter().cloned()).collect(),
            ..header
        })
    }

    /// Whether every row of the published screen is known.
    pub fn is_complete(&self) -> bool {
        !self.rows.is_empty() && self.rows.iter().all(|r| !r.is_empty())
    }

    /// Plan row copies and unchanged-row elisions on `dirty` WITHOUT committing yet.
    /// Pair with [`Self::commit_owned`] after wire-encoding `dirty` so `dirty.dirty_rows` can be
    /// moved into the shadow in O(1) with zero `Cell::clone`s.
    pub fn plan(&mut self, dirty: &mut DirtyFrame, forced_full: bool) {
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
        if resized {
            self.cols = dirty.cols;
            self.rows.resize_with(rows, Vec::new);
            self.rows.truncate(rows);
            for r in &mut self.rows {
                r.clear();
            }
            self.hashes.resize(rows, 0);
            self.hashes.fill(0);
        } else if dirty.full {
            for r in &mut self.rows {
                r.clear();
            }
            self.hashes.fill(0);
        }
        self.new_hashes.clear();
        if dirty.dirty_rows.is_empty() {
            return;
        }

        self.new_hashes.extend(
            dirty
                .dirty_rows
                .iter()
                .map(|(_, cells)| hash_row_cells(cells)),
        );

        if !(dirty.full || resized) {
            self.plan_copies(dirty);
        }
    }

    /// Commit `row_copies` in place using O(1) `Vec` swaps whenever `src` is overwritten by a
    /// later copy or by a dirty row, falling back to `clone_from` only when `src` survives untouched.
    fn commit_copies(&mut self, row_copies: &[(u16, u16)], dirty_rows: &[(u16, Vec<Cell>)]) {
        if row_copies.is_empty() {
            return;
        }
        let rows = self.rows.len();
        let mut overwritten_bits = [0u64; 8];
        let mut overwritten_vec = if rows > 512 {
            vec![false; rows]
        } else {
            Vec::new()
        };
        let mut mark = |y: usize| {
            if y < rows {
                if y < 512 {
                    overwritten_bits[y >> 6] |= 1u64 << (y & 63);
                } else {
                    overwritten_vec[y] = true;
                }
            }
        };
        for &(dst, _) in row_copies {
            mark(dst as usize);
        }
        for (y, _) in dirty_rows {
            mark(*y as usize);
        }

        for &(dst, src) in row_copies {
            let (dst, src) = (dst as usize, src as usize);
            if dst == src || dst >= rows || src >= rows {
                continue;
            }
            let src_overwritten = if src < 512 {
                (overwritten_bits[src >> 6] & (1u64 << (src & 63))) != 0
            } else {
                overwritten_vec[src]
            };
            if src_overwritten {
                // Every copy uses the same `delta != 0` in monotonic order, so `src` is never
                // read by any later copy; since it is overwritten later, an O(1) swap is exact.
                self.rows.swap(dst, src);
            } else if dst < src {
                let (head, tail) = self.rows.split_at_mut(src);
                head[dst].clone_from(&tail[0]);
            } else {
                let (head, tail) = self.rows.split_at_mut(dst);
                tail[0].clone_from(&head[src]);
            }
            self.hashes[dst] = self.hashes[src];
        }
    }

    /// Commit a planned `DirtyFrame` by moving its `dirty_rows` `Vec<Cell>`s into the shadow in O(1).
    pub fn commit_owned(&mut self, dirty: DirtyFrame) {
        let rows = self.rows.len();
        self.commit_copies(&dirty.row_copies, &dirty.dirty_rows);
        for ((y, cells), &h) in dirty.dirty_rows.into_iter().zip(&self.new_hashes) {
            let y = y as usize;
            if y < rows {
                self.rows[y] = cells;
                self.hashes[y] = h;
            }
        }
    }

    /// Rewrite `dirty` so rows reproducible from the previously published state become
    /// `row_copies`, then record the published result as the new shadow.
    ///
    /// `forced_full` marks a full snapshot requested by the server (a receiver may hold no prior
    /// state), which is never downgraded.
    pub fn apply(&mut self, dirty: &mut DirtyFrame, forced_full: bool) {
        self.plan(dirty, forced_full);
        let rows = self.rows.len();
        self.commit_copies(&dirty.row_copies, &dirty.dirty_rows);
        for ((y, cells), &h) in dirty.dirty_rows.iter().zip(&self.new_hashes) {
            let y = *y as usize;
            if y < rows {
                self.rows[y].clone_from(cells);
                self.hashes[y] = h;
            }
        }
    }

    /// Pick the dominant scroll delta and move matching rows out of `dirty.dirty_rows` into
    /// `dirty.row_copies`.
    fn plan_copies(&mut self, dirty: &mut DirtyFrame) {
        if dirty.dirty_rows.len() < MIN_DELTA_VOTES as usize {
            return;
        }
        let rows = self.rows.len();
        self.votes.clear();

        if dirty.dirty_rows.len() <= LINEAR_SCAN_MAX_DIRTY {
            // Small partial update: scan the contiguous `hashes` slice directly rather than
            // clearing and rebuilding the full-viewport `HashMap` on every sparse frame.
            for ((y, _), &h) in dirty.dirty_rows.iter().zip(&self.new_hashes) {
                if usize::from(*y) >= rows {
                    continue;
                }
                let mut found_src = 0u16;
                let mut count = 0u8;
                for (i, &oh) in self.hashes.iter().enumerate() {
                    if oh == h && !self.rows[i].is_empty() {
                        if count == 0 {
                            found_src = i as u16;
                        }
                        count = count.saturating_add(1);
                        if count > MAX_HASH_DUPLICATES + 1 {
                            break;
                        }
                    }
                }
                if count == 0 || count > MAX_HASH_DUPLICATES + 1 || found_src == *y {
                    continue;
                }
                let delta = i32::from(found_src) - i32::from(*y);
                match self.votes.iter_mut().find(|(d, _)| *d == delta) {
                    Some((_, n)) => *n += 1,
                    None => self.votes.push((delta, 1)),
                }
            }
        } else {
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
            for ((y, _), h) in dirty.dirty_rows.iter().zip(&self.new_hashes) {
                if usize::from(*y) >= rows {
                    continue;
                }
                let Some(&(src, dups)) = self.index.get(h) else {
                    continue;
                };
                if dups > MAX_HASH_DUPLICATES || src == *y {
                    continue;
                }
                let delta = i32::from(src) - i32::from(*y);
                match self.votes.iter_mut().find(|(d, _)| *d == delta) {
                    Some((_, n)) => *n += 1,
                    None => self.votes.push((delta, 1)),
                }
            }
        }

        let winning_delta = self
            .votes
            .iter()
            .max_by_key(|(_, n)| *n)
            .and_then(|&(d, n)| (n >= MIN_DELTA_VOTES).then_some(d));

        // Elide rows byte-identical to their own old slot (`delta == 0`: static borders,
        // footers, untouched split halves) and convert rows matching `y + winning_delta` into
        // `row_copies`.
        self.kept_hashes.clear();
        let old_rows = &self.rows;
        let old_hashes = &self.hashes;
        let new_hashes = &self.new_hashes;
        let kept_hashes = &mut self.kept_hashes;
        let copies = &mut dirty.row_copies;
        let mut i = 0;
        dirty.dirty_rows.retain(|(y, cells)| {
            let h = new_hashes[i];
            i += 1;
            let yu = usize::from(*y);
            if yu < rows && old_hashes[yu] == h && old_rows[yu] == *cells {
                return false;
            }
            let copy_from = winning_delta
                .map(|delta| i32::from(*y) + delta)
                .filter(|&src| {
                    yu < rows && (0..rows as i32).contains(&src) && {
                        let src = src as usize;
                        old_hashes[src] == h && old_rows[src] == *cells
                    }
                });
            match copy_from {
                Some(src) => copies.push((*y, src as u16)),
                None => kept_hashes.push(h),
            }
            copy_from.is_none()
        });
        std::mem::swap(&mut self.new_hashes, &mut self.kept_hashes);
        if let Some(delta) = winning_delta {
            if delta > 0 {
                dirty.row_copies.sort_unstable_by_key(|&(dst, _)| dst);
            } else {
                dirty
                    .row_copies
                    .sort_unstable_by_key(|&(dst, _)| std::cmp::Reverse(dst));
            }
        }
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
        b.dirty_rows[1].1[0].set_has_explicit_bg(true);
        b.dirty_rows[1].1[0].bg = Rgb::new(9, 9, 9);
        let (recv, copies, encoded) = run(vec![a, b]);
        assert_eq!(copies, vec![(0, 1), (2, 3), (3, 4)]);
        assert_eq!(encoded, 2);
        assert_eq!(text(&recv), ["b", "c", "d", "e", "f"]);
        assert!(recv.cells[COLS as usize].has_explicit_bg());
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
    }

    #[test]
    fn out_of_bounds_dirty_row_does_not_panic() {
        let mut shadow = RowShadow::default();
        let mut first = frame(true, &screen(["a", "b", "c", "d", "e"]));
        shadow.apply(&mut first, false);

        // Synthetic malformed update with y >= rows and a negative-delta match.
        let mut bad = frame(false, &[(1, "a"), (2, "b"), (5, "e")]);
        shadow.apply(&mut bad, false);
        assert!(bad.row_copies.iter().all(|&(dst, src)| dst < 5 && src < 5));
    }

    #[test]
    fn sparse_non_scroll_update_does_not_populate_index() {
        let mut shadow = RowShadow::default();
        let mut first = frame(true, &screen(["a", "b", "c", "d", "e"]));
        shadow.apply(&mut first, false);
        assert!(shadow.index.is_empty());

        let mut sparse = frame(false, &[(0, "x"), (4, "y")]);
        shadow.apply(&mut sparse, false);
        assert!(sparse.row_copies.is_empty());
        assert!(
            shadow.index.is_empty(),
            "small partial updates should use linear hash scan, not rebuild index"
        );
    }
}
