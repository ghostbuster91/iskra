//! Pure cell-grid text selection model (char, word, and line selection) + plain-text extraction.

use iskra_proto::PaneId;
use iskra_vt::{CellWidth, Frame};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    Char,
    Word,
    Line,
    Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub pane: PaneId,
    /// Anchor cell `(row, col)` where selection started.
    pub anchor: (u16, u16),
    /// Current head cell `(row, col)` where drag ended.
    pub head: (u16, u16),
    pub mode: SelectionMode,
}

impl Selection {
    pub fn new(pane: PaneId, row: u16, col: u16, mode: SelectionMode) -> Self {
        Self {
            pane,
            anchor: (row, col),
            head: (row, col),
            mode,
        }
    }

    pub fn update_head(&mut self, row: u16, col: u16) {
        self.head = (row, col);
    }

    /// Compute normalized inclusive cell bounds `((start_row, start_col), (end_row, end_col))`
    /// expanded according to `self.mode` (`Char`, `Word`, or `Line`).
    pub fn normalized_bounds(&self, frame: &Frame) -> Option<((u16, u16), (u16, u16))> {
        if frame.cols == 0 || frame.rows == 0 {
            return None;
        }
        let max_r = frame.rows - 1;
        let max_c = frame.cols - 1;
        let a = (self.anchor.0.min(max_r), self.anchor.1.min(max_c));
        let b = (self.head.0.min(max_r), self.head.1.min(max_c));
        let (start, end) = if a <= b { (a, b) } else { (b, a) };

        match self.mode {
            SelectionMode::Char => {
                let (first, _) = char_cols(frame, start.0, start.1);
                let (_, last) = char_cols(frame, end.0, end.1);
                Some(((start.0, first), (end.0, last)))
            }
            SelectionMode::Line => Some(((start.0, 0), (end.0, max_c))),
            SelectionMode::Block => {
                let c0 = start.1.min(end.1);
                let c1 = start.1.max(end.1);
                Some(((start.0, c0), (end.0, c1)))
            }
            SelectionMode::Word => {
                let (s_col, _) = word_bounds_at(frame, start.0, start.1);
                let (_, e_col) = word_bounds_at(frame, end.0, end.1);
                Some(((start.0, s_col), (end.0, e_col)))
            }
        }
    }

    /// Inclusive column span `(c0, c1)` selected on `row`, if any.
    pub fn row_span(&self, frame: &Frame, row: u16) -> Option<(u16, u16)> {
        let ((sr, sc), (er, ec)) = self.normalized_bounds(frame)?;
        if row < sr || row > er {
            return None;
        }
        if self.mode == SelectionMode::Block {
            return Some((sc, ec));
        }
        let max_c = frame.cols.saturating_sub(1);
        let c0 = if row == sr { sc } else { 0 };
        let c1 = if row == er { ec } else { max_c };
        Some((c0, c1))
    }

    /// Extract selected cells as UTF-8 text with trailing spaces trimmed per line. A line the
    /// terminal soft-wrapped comes out as the one line it is; a block is the grid's rows.
    pub fn extract_text(&self, frame: &Frame) -> String {
        let Some(((sr, _), (er, _))) = self.normalized_bounds(frame) else {
            return String::new();
        };
        let mut out = String::new();
        for row in sr..=er {
            let Some((c0, c1)) = self.row_span(frame, row) else {
                continue;
            };
            let mut line = String::new();
            for col in c0..=c1 {
                if let Some(cell) = frame.cell(row, col) {
                    if matches!(cell.width(), CellWidth::SpacerTail | CellWidth::SpacerHead) {
                        continue;
                    }
                    if cell.text.is_empty() {
                        line.push(' ');
                    } else {
                        line.push_str(&cell.text);
                    }
                }
            }
            // The same rule as the server's `Terminal::extract_screen_range`, which yanks
            // what is not all on screen.
            let wraps = row < er
                && self.mode != SelectionMode::Block
                && frame.row_continues_previous(row + 1);
            if wraps {
                out.push_str(&line);
            } else {
                out.push_str(line.trim_end());
                if row < er {
                    out.push('\n');
                }
            }
        }
        out
    }
}

fn is_word_char(text: &str) -> bool {
    let Some(ch) = text.chars().next() else {
        return false;
    };
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':' | '~')
}

/// The first and the last column of the character that covers `col`.
fn char_cols(frame: &Frame, row: u16, col: u16) -> (u16, u16) {
    let width = |col| frame.cell(row, col).map(|c| c.width());
    let first = match width(col) {
        Some(CellWidth::SpacerTail) => col.saturating_sub(1),
        _ => col,
    };
    let wide = width(first) == Some(CellWidth::Wide) && first + 1 < frame.cols;
    (first, first + u16::from(wide))
}

pub(crate) fn word_bounds_at(frame: &Frame, row: u16, col: u16) -> (u16, u16) {
    let cols = frame.cols;
    if cols == 0 {
        return (0, 0);
    }
    let (col, last) = char_cols(frame, row, col.min(cols - 1));
    let target_word = frame
        .cell(row, col)
        .is_some_and(|c| is_word_char(c.text.as_str()));

    let matches_kind = |c: u16| -> bool {
        frame.cell(row, c).is_some_and(|cell| {
            let w = is_word_char(cell.text.as_str());
            if target_word {
                w
            } else {
                !w && !cell.text.is_empty() && cell.text != " "
            }
        })
    };

    if !target_word
        && frame
            .cell(row, col)
            .is_none_or(|c| c.text.is_empty() || c.text == " ")
    {
        return (col, last);
    }

    let mut left = col;
    while left > 0 {
        let (before, _) = char_cols(frame, row, left - 1);
        if !matches_kind(before) {
            break;
        }
        left = before;
    }
    let mut right = last;
    while right + 1 < cols && matches_kind(right + 1) {
        right = char_cols(frame, row, right + 1).1;
    }
    (left, right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_vt::Rgb;

    fn frame_from_lines(lines: &[&str], cols: u16) -> Frame {
        let mut f = Frame::blank(cols, lines.len() as u16, Rgb::default(), Rgb::default());
        for (r, line) in lines.iter().enumerate() {
            for (c, ch) in line.chars().enumerate() {
                if c < cols as usize {
                    f.cells[r * cols as usize + c].text = iskra_vt::CellText::from_char(ch);
                }
            }
        }
        f.refresh_row_metadata();
        f
    }

    #[test]
    fn char_selection_handles_reverse_drag_and_multiline() {
        let frame = frame_from_lines(&["hello world", "second line"], 20);
        let mut sel = Selection::new(PaneId(1), 1, 5, SelectionMode::Char);
        sel.update_head(0, 6);
        assert_eq!(sel.extract_text(&frame), "world\nsecond");
    }

    #[test]
    fn word_selection_expands_paths_and_identifiers() {
        let frame = frame_from_lines(&["open /home/u/iskra now"], 30);
        let sel = Selection::new(PaneId(1), 0, 12, SelectionMode::Word);
        assert_eq!(sel.extract_text(&frame), "/home/u/iskra");
    }

    #[test]
    fn a_wide_character_is_selected_by_either_of_its_cells() {
        // `ab 日本語x c`, the wide ones two cells each.
        let mut frame = frame_from_lines(&["ab 日 本 語 x c"], 14);
        for lead in [3, 5, 7] {
            frame.cells[lead].set_width(CellWidth::Wide);
            frame.cells[lead + 1].set_width(CellWidth::SpacerTail);
            frame.cells[lead + 1].text = iskra_vt::CellText::default();
        }
        for col in 3..=9 {
            let sel = Selection::new(PaneId(1), 0, col, SelectionMode::Word);
            assert_eq!(sel.extract_text(&frame), "日本語x", "from column {col}");
            assert_eq!(sel.row_span(&frame, 0), Some((3, 9)));
        }
        // From the right half of the first to the left half of the second, both ways.
        for (from, to) in [(4, 5), (5, 4)] {
            let mut sel = Selection::new(PaneId(1), 0, from, SelectionMode::Char);
            sel.update_head(0, to);
            assert_eq!(sel.extract_text(&frame), "日本");
            assert_eq!(sel.row_span(&frame, 0), Some((3, 6)));
        }
    }

    #[test]
    fn a_soft_wrapped_line_is_copied_as_one_line() {
        let mut frame = frame_from_lines(&["see /tmp/a", "-long/path", " ok", "next"], 10);
        for row in [1, 2] {
            frame.cells[row * 10].flags |= iskra_vt::CELL_FLAG_WRAP_CONTINUATION;
        }
        let mut sel = Selection::new(PaneId(1), 0, 4, SelectionMode::Char);
        sel.update_head(1, 9);
        assert_eq!(sel.extract_text(&frame), "/tmp/a-long/path");
        let mut sel = Selection::new(PaneId(1), 0, 0, SelectionMode::Line);
        sel.update_head(3, 0);
        assert_eq!(sel.extract_text(&frame), "see /tmp/a-long/path ok\nnext");
        // A block is cut out of the grid as it is.
        let mut sel = Selection::new(PaneId(1), 0, 4, SelectionMode::Block);
        sel.update_head(1, 5);
        assert_eq!(sel.extract_text(&frame), "/t\ng/");
    }

    #[test]
    fn line_selection_grabs_full_rows_trimmed() {
        let frame = frame_from_lines(&["alpha  ", "beta   ", "gamma  "], 12);
        let mut sel = Selection::new(PaneId(1), 0, 2, SelectionMode::Line);
        sel.update_head(1, 0);
        assert_eq!(sel.extract_text(&frame), "alpha\nbeta");
    }
}
