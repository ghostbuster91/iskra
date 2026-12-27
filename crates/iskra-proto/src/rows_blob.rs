//! Compact flat binary codec for [`crate::WireFrameUpdate::rows_blob`].
//!
//! Replaces nested `Vec<(u16, Vec<WireCellRun>)>` (~68 `Vec`s + ~500 `String`s allocated per full
//! frame on both server and GUI) with a single contiguous byte buffer serialized via `memcpy`.
//!
//! ## Wire Layout
//!
//! A `rows_blob` is a sequence of row records:
//! ```text
//! row_idx: u16 LE
//! row_byte_len: u32 LE
//! runs: [u8; row_byte_len]
//! ```
//!
//! Each row record contains a sequence of run opcodes:
//! - `0x00`: `Blank` (default bg), `count: u8`
//! - `0x01`: `Blank` (default bg), `count: u16 LE`
//! - `0x02`: `BlankBg` (explicit bg), `count: u8`, `bg: [u8; 3]`
//! - `0x03`: `BlankBg` (explicit bg), `count: u16 LE`, `bg: [u8; 3]`
//! - `0x20..=0x3F`: `Span` — bitflags in low 5 bits:
//!   - bit 0 (`0x01`): `HAS_BG` (`WIRE_FLAG_HAS_EXPLICIT_BG` implied)
//!   - bit 1 (`0x02`): `HAS_ATTRS` (explicit `flags: u16 LE` present)
//!   - bit 2 (`0x04`): `IS_ASCII` (pure ASCII bytes; `cell_count == byte_len`)
//!   - bit 3 (`0x08`): `SAME_STYLE` (reuse previous `Span`/`SingleAscii` `(fg, bg, flags)` in row)
//!   - bit 4 (`0x10`): `LONG_LEN` (`0` = `len: u8`, `1` = `len: u16 LE`)
//!   - Payload: `[fg: 3B]`, `[bg: 3B if HAS_BG]`, `[flags: u16 LE if HAS_ATTRS]` (all omitted when
//!     `SAME_STYLE`), `len` (1 or 2 B), `text: [u8; len]`
//! - `0x40..=0x43`: `SingleAscii` — bit 0 = `HAS_BG`, bit 1 = `HAS_ATTRS`:
//!   - Payload: `byte: u8`, `fg: [u8; 3]`, `[bg: 3B if HAS_BG]`, `[flags: u16 LE if HAS_ATTRS]`
//! - `0x50`: `Cell` (wide, spacer, grapheme cluster, or empty styled cell):
//!   - Payload: `width: u8`, `flags: u16 LE`, `fg: [u8; 3]`, `[bg: 3B if flags & HAS_EXPLICIT_BG]`,
//!     `text_len: u16 LE`, `text: [u8; text_len]`
//! - `0x51`: `LineColor`, `rgb: [u8; 3]`: the underlines of the runs that follow in this row have
//!   this color, where their flags have `WIRE_FLAG_HAS_LINE_COLOR`
//!
//! `flags` are the `WIRE_FLAG_*` bits. A row that goes on from a soft-wrapped one has
//! `WIRE_FLAG_WRAP_CONTINUATION` on its first cell, so that cell is a run of its own.

use crate::{
    WIRE_FLAG_HAS_EXPLICIT_BG, WIRE_FLAG_HAS_LINE_COLOR, WIRE_FLAG_WRAP_CONTINUATION,
    WireCellWidth, WireRgb,
};

const OP_BLANK_U8: u8 = 0x00;
const OP_BLANK_U16: u8 = 0x01;
const OP_BLANK_BG_U8: u8 = 0x02;
const OP_BLANK_BG_U16: u8 = 0x03;

const OP_SPAN_BASE: u8 = 0x20;
const OP_SPAN_END: u8 = 0x3F;
const OP_SPAN_HAS_BG: u8 = 0x01;
const OP_SPAN_HAS_ATTRS: u8 = 0x02;
const OP_SPAN_ASCII: u8 = 0x04;
const OP_SPAN_SAME_STYLE: u8 = 0x08;
const OP_SPAN_LONG_LEN: u8 = 0x10;

const OP_ASCII1_BASE: u8 = 0x40;
const OP_ASCII1_END: u8 = 0x43;
const OP_ASCII1_HAS_BG: u8 = 0x01;
const OP_ASCII1_HAS_ATTRS: u8 = 0x02;

const OP_CELL: u8 = 0x50;
const OP_LINE_COLOR: u8 = 0x51;

const WIRE_FLAGS_MASK: u16 = 0x03FF | WIRE_FLAG_WRAP_CONTINUATION | WIRE_FLAG_HAS_LINE_COLOR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StyleKey {
    fg: WireRgb,
    bg: Option<WireRgb>,
    flags: u16,
}

/// Zero-allocation encoder writing dirty rows directly into a flat `Vec<u8>`.
pub struct RowBlobWriter<'a> {
    out: &'a mut Vec<u8>,
    row_len_offset: Option<usize>,
    prev_style: Option<StyleKey>,
}

impl<'a> RowBlobWriter<'a> {
    #[inline]
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            row_len_offset: None,
            prev_style: None,
        }
    }

    #[inline]
    pub fn begin_row(&mut self, row_idx: u16) {
        debug_assert!(self.row_len_offset.is_none(), "nested begin_row");
        self.out.extend_from_slice(&row_idx.to_le_bytes());
        self.row_len_offset = Some(self.out.len());
        self.out.extend_from_slice(&[0u8; 4]);
        self.prev_style = None;
    }

    #[inline]
    pub fn end_row(&mut self) {
        if let Some(len_off) = self.row_len_offset.take() {
            let body_len = (self.out.len() - (len_off + 4)) as u32;
            self.out[len_off..len_off + 4].copy_from_slice(&body_len.to_le_bytes());
        }
    }

    #[inline]
    pub fn write_blank(&mut self, count: u16, bg: Option<WireRgb>) {
        if count == 0 {
            return;
        }
        match bg {
            None => {
                if count <= u16::from(u8::MAX) {
                    self.out.extend_from_slice(&[OP_BLANK_U8, count as u8]);
                } else {
                    let c = count.to_le_bytes();
                    self.out.extend_from_slice(&[OP_BLANK_U16, c[0], c[1]]);
                }
            }
            Some(rgb) => {
                if count <= u16::from(u8::MAX) {
                    self.out
                        .extend_from_slice(&[OP_BLANK_BG_U8, count as u8, rgb.r, rgb.g, rgb.b]);
                } else {
                    let c = count.to_le_bytes();
                    self.out
                        .extend_from_slice(&[OP_BLANK_BG_U16, c[0], c[1], rgb.r, rgb.g, rgb.b]);
                }
            }
        }
    }

    /// The color of the underlines from here to the end of the row, for the runs that have
    /// `WIRE_FLAG_HAS_LINE_COLOR`.
    #[inline]
    pub fn write_line_color(&mut self, rgb: WireRgb) {
        self.out
            .extend_from_slice(&[OP_LINE_COLOR, rgb.r, rgb.g, rgb.b]);
    }

    #[inline]
    pub fn write_single_ascii(&mut self, byte: u8, fg: WireRgb, bg: Option<WireRgb>, flags: u16) {
        debug_assert!(byte < 0x80);
        let flags = (flags & (WIRE_FLAGS_MASK & !WIRE_FLAG_HAS_EXPLICIT_BG))
            | if bg.is_some() {
                WIRE_FLAG_HAS_EXPLICIT_BG
            } else {
                0
            };
        let style = StyleKey { fg, bg, flags };
        // If style matches previous run in this row, a 3-byte `Span(SAME_STYLE, ASCII, len=1)` is
        // even smaller than `SingleAscii` (5-10 bytes).
        if self.prev_style == Some(style) {
            self.out.extend_from_slice(&[
                OP_SPAN_BASE | OP_SPAN_ASCII | OP_SPAN_SAME_STYLE,
                1,
                byte,
            ]);
            return;
        }
        let has_attrs = (flags & !WIRE_FLAG_HAS_EXPLICIT_BG) != 0;
        let mut op = OP_ASCII1_BASE;
        if bg.is_some() {
            op |= OP_ASCII1_HAS_BG;
        }
        if has_attrs {
            op |= OP_ASCII1_HAS_ATTRS;
        }
        self.out.extend_from_slice(&[op, byte, fg.r, fg.g, fg.b]);
        if let Some(bg_rgb) = bg {
            self.out.extend_from_slice(&[bg_rgb.r, bg_rgb.g, bg_rgb.b]);
        }
        if has_attrs {
            self.out.extend_from_slice(&flags.to_le_bytes());
        }
        self.prev_style = Some(style);
    }

    #[inline]
    pub fn write_span(
        &mut self,
        text: &[u8],
        is_ascii: bool,
        fg: WireRgb,
        bg: Option<WireRgb>,
        flags: u16,
    ) {
        if text.is_empty() {
            return;
        }
        let flags = (flags & (WIRE_FLAGS_MASK & !WIRE_FLAG_HAS_EXPLICIT_BG))
            | if bg.is_some() {
                WIRE_FLAG_HAS_EXPLICIT_BG
            } else {
                0
            };
        let style = StyleKey { fg, bg, flags };
        let has_attrs = (flags & !WIRE_FLAG_HAS_EXPLICIT_BG) != 0;

        // Split spans > u16::MAX on UTF-8 char boundaries (impossible for normal terminals,
        // guarded so decoders never see truncated multi-byte sequences).
        let mut rest = text;
        while !rest.is_empty() {
            let split = if rest.len() <= u16::MAX as usize {
                rest.len()
            } else if is_ascii {
                u16::MAX as usize
            } else {
                let mut cut = u16::MAX as usize;
                while cut > 0 && (rest[cut] & 0xC0) == 0x80 {
                    cut -= 1;
                }
                if cut == 0 { u16::MAX as usize } else { cut }
            };
            let (chunk, next_rest) = rest.split_at(split);
            rest = next_rest;
            let same_style = self.prev_style == Some(style);
            let mut op = OP_SPAN_BASE;
            if is_ascii {
                op |= OP_SPAN_ASCII;
            }
            if chunk.len() > usize::from(u8::MAX) {
                op |= OP_SPAN_LONG_LEN;
            }
            if same_style {
                op |= OP_SPAN_SAME_STYLE;
                self.out.push(op);
            } else {
                if bg.is_some() {
                    op |= OP_SPAN_HAS_BG;
                }
                if has_attrs {
                    op |= OP_SPAN_HAS_ATTRS;
                }
                self.out.extend_from_slice(&[op, fg.r, fg.g, fg.b]);
                if let Some(bg_rgb) = bg {
                    self.out.extend_from_slice(&[bg_rgb.r, bg_rgb.g, bg_rgb.b]);
                }
                if has_attrs {
                    self.out.extend_from_slice(&flags.to_le_bytes());
                }
                self.prev_style = Some(style);
            }
            if chunk.len() > usize::from(u8::MAX) {
                self.out
                    .extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            } else {
                self.out.push(chunk.len() as u8);
            }
            self.out.extend_from_slice(chunk);
        }
    }

    #[inline]
    pub fn write_cell(
        &mut self,
        text: &str,
        fg: WireRgb,
        bg: Option<WireRgb>,
        flags: u16,
        width: WireCellWidth,
    ) {
        let flags = (flags & (WIRE_FLAGS_MASK & !WIRE_FLAG_HAS_EXPLICIT_BG))
            | if bg.is_some() {
                WIRE_FLAG_HAS_EXPLICIT_BG
            } else {
                0
            };
        let width_byte = match width {
            WireCellWidth::Narrow => 0u8,
            WireCellWidth::Wide => 1,
            WireCellWidth::SpacerTail => 2,
            WireCellWidth::SpacerHead => 3,
        };
        let f = flags.to_le_bytes();
        self.out
            .extend_from_slice(&[OP_CELL, width_byte, f[0], f[1], fg.r, fg.g, fg.b]);
        if let Some(bg_rgb) = bg {
            self.out.extend_from_slice(&[bg_rgb.r, bg_rgb.g, bg_rgb.b]);
        }
        let bytes = text.as_bytes();
        let len = if bytes.len() <= u16::MAX as usize {
            bytes.len()
        } else {
            text.floor_char_boundary(u16::MAX as usize)
        };
        self.out.extend_from_slice(&(len as u16).to_le_bytes());
        self.out.extend_from_slice(&bytes[..len]);
    }
}

/// Zero-allocation decoded run yielded by [`RowRunsIter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowedRun<'a> {
    /// No cells: see [`RowBlobWriter::write_line_color`].
    LineColor(WireRgb),
    Blank {
        count: u16,
        bg: Option<WireRgb>,
    },
    SingleAscii {
        byte: u8,
        fg: WireRgb,
        bg: Option<WireRgb>,
        flags: u16,
    },
    AsciiSpan {
        bytes: &'a [u8],
        fg: WireRgb,
        bg: Option<WireRgb>,
        flags: u16,
    },
    Utf8Span {
        text: &'a str,
        fg: WireRgb,
        bg: Option<WireRgb>,
        flags: u16,
    },
    Cell {
        text: &'a str,
        fg: WireRgb,
        bg: Option<WireRgb>,
        flags: u16,
        width: WireCellWidth,
    },
}

/// Zero-allocation iterator over `(row_idx, RowRunsIter)` records inside `rows_blob`.
#[derive(Clone, Copy)]
pub struct RowBlobIter<'a> {
    rest: &'a [u8],
}

impl<'a> RowBlobIter<'a> {
    #[inline]
    pub fn new(blob: &'a [u8]) -> Self {
        Self { rest: blob }
    }
}

impl<'a> Iterator for RowBlobIter<'a> {
    type Item = (u16, RowRunsIter<'a>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.len() < 6 {
            self.rest = &[];
            return None;
        }
        let row_idx = u16::from_le_bytes([self.rest[0], self.rest[1]]);
        let body_len =
            u32::from_le_bytes([self.rest[2], self.rest[3], self.rest[4], self.rest[5]]) as usize;
        let body_end = 6usize.checked_add(body_len)?;
        if body_end > self.rest.len() {
            self.rest = &[];
            return None;
        }
        let body = &self.rest[6..body_end];
        self.rest = &self.rest[body_end..];
        Some((
            row_idx,
            RowRunsIter {
                rest: body,
                prev_style: None,
            },
        ))
    }
}

/// Zero-allocation iterator over [`BorrowedRun`] elements inside a single encoded row record.
#[derive(Clone, Copy)]
pub struct RowRunsIter<'a> {
    rest: &'a [u8],
    prev_style: Option<StyleKey>,
}

impl<'a> RowRunsIter<'a> {
    #[inline]
    fn take_u8(&mut self) -> Option<u8> {
        let (&b, tail) = self.rest.split_first()?;
        self.rest = tail;
        Some(b)
    }

    #[inline]
    fn take_u16(&mut self) -> Option<u16> {
        if self.rest.len() < 2 {
            return None;
        }
        let v = u16::from_le_bytes([self.rest[0], self.rest[1]]);
        self.rest = &self.rest[2..];
        Some(v)
    }

    #[inline]
    fn take_rgb(&mut self) -> Option<WireRgb> {
        if self.rest.len() < 3 {
            return None;
        }
        let rgb = WireRgb {
            r: self.rest[0],
            g: self.rest[1],
            b: self.rest[2],
        };
        self.rest = &self.rest[3..];
        Some(rgb)
    }

    #[inline]
    fn take_bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        if self.rest.len() < len {
            return None;
        }
        let (head, tail) = self.rest.split_at(len);
        self.rest = tail;
        Some(head)
    }
}

impl<'a> Iterator for RowRunsIter<'a> {
    type Item = BorrowedRun<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let item = self.next_inner();
        if item.is_none() {
            self.rest = &[];
        }
        item
    }
}

impl<'a> RowRunsIter<'a> {
    #[inline]
    fn next_inner(&mut self) -> Option<BorrowedRun<'a>> {
        let op = self.take_u8()?;
        match op {
            OP_BLANK_U8 => {
                let count = u16::from(self.take_u8()?);
                Some(BorrowedRun::Blank { count, bg: None })
            }
            OP_BLANK_U16 => {
                let count = self.take_u16()?;
                Some(BorrowedRun::Blank { count, bg: None })
            }
            OP_BLANK_BG_U8 => {
                let count = u16::from(self.take_u8()?);
                let bg = self.take_rgb()?;
                Some(BorrowedRun::Blank {
                    count,
                    bg: Some(bg),
                })
            }
            OP_BLANK_BG_U16 => {
                let count = self.take_u16()?;
                let bg = self.take_rgb()?;
                Some(BorrowedRun::Blank {
                    count,
                    bg: Some(bg),
                })
            }
            OP_SPAN_BASE..=OP_SPAN_END => {
                let is_ascii = (op & OP_SPAN_ASCII) != 0;
                let same_style = (op & OP_SPAN_SAME_STYLE) != 0;
                let long_len = (op & OP_SPAN_LONG_LEN) != 0;
                let style = if same_style {
                    self.prev_style?
                } else {
                    let fg = self.take_rgb()?;
                    let bg = if (op & OP_SPAN_HAS_BG) != 0 {
                        Some(self.take_rgb()?)
                    } else {
                        None
                    };
                    let mut flags = if (op & OP_SPAN_HAS_ATTRS) != 0 {
                        self.take_u16()? & (WIRE_FLAGS_MASK & !WIRE_FLAG_HAS_EXPLICIT_BG)
                    } else {
                        0
                    };
                    if bg.is_some() {
                        flags |= WIRE_FLAG_HAS_EXPLICIT_BG;
                    }
                    let s = StyleKey { fg, bg, flags };
                    self.prev_style = Some(s);
                    s
                };
                let len = if long_len {
                    self.take_u16()? as usize
                } else {
                    self.take_u8()? as usize
                };
                let bytes = self.take_bytes(len)?;
                if is_ascii {
                    if !bytes.is_ascii() {
                        self.rest = &[];
                        return None;
                    }
                    Some(BorrowedRun::AsciiSpan {
                        bytes,
                        fg: style.fg,
                        bg: style.bg,
                        flags: style.flags,
                    })
                } else {
                    let Ok(text) = std::str::from_utf8(bytes) else {
                        self.rest = &[];
                        return None;
                    };
                    Some(BorrowedRun::Utf8Span {
                        text,
                        fg: style.fg,
                        bg: style.bg,
                        flags: style.flags,
                    })
                }
            }
            OP_ASCII1_BASE..=OP_ASCII1_END => {
                let byte = self.take_u8()?;
                if byte >= 0x80 {
                    self.rest = &[];
                    return None;
                }
                let fg = self.take_rgb()?;
                let bg = if (op & OP_ASCII1_HAS_BG) != 0 {
                    Some(self.take_rgb()?)
                } else {
                    None
                };
                let mut flags = if (op & OP_ASCII1_HAS_ATTRS) != 0 {
                    self.take_u16()? & (WIRE_FLAGS_MASK & !WIRE_FLAG_HAS_EXPLICIT_BG)
                } else {
                    0
                };
                if bg.is_some() {
                    flags |= WIRE_FLAG_HAS_EXPLICIT_BG;
                }
                self.prev_style = Some(StyleKey { fg, bg, flags });
                Some(BorrowedRun::SingleAscii {
                    byte,
                    fg,
                    bg,
                    flags,
                })
            }
            OP_LINE_COLOR => Some(BorrowedRun::LineColor(self.take_rgb()?)),
            OP_CELL => {
                let width = match self.take_u8()? {
                    1 => WireCellWidth::Wide,
                    2 => WireCellWidth::SpacerTail,
                    3 => WireCellWidth::SpacerHead,
                    _ => WireCellWidth::Narrow,
                };
                let flags = self.take_u16()? & WIRE_FLAGS_MASK;
                let fg = self.take_rgb()?;
                let bg = if (flags & WIRE_FLAG_HAS_EXPLICIT_BG) != 0 {
                    Some(self.take_rgb()?)
                } else {
                    None
                };
                let len = self.take_u16()? as usize;
                let bytes = self.take_bytes(len)?;
                let Ok(text) = std::str::from_utf8(bytes) else {
                    self.rest = &[];
                    return None;
                };
                Some(BorrowedRun::Cell {
                    text,
                    fg,
                    bg,
                    flags,
                    width,
                })
            }
            _ => {
                self.rest = &[];
                None
            }
        }
    }
}

/// Count total encoded runs across all rows in `blob` (for diagnostics / benchmarks).
pub fn count_runs(blob: &[u8]) -> usize {
    RowBlobIter::new(blob).map(|(_, runs)| runs.count()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WIRE_FLAG_BOLD;

    #[test]
    fn roundtrips_all_run_kinds_and_same_style_reuse() {
        let mut blob = Vec::new();
        let fg = WireRgb {
            r: 220,
            g: 215,
            b: 186,
        };
        let bg = WireRgb {
            r: 31,
            g: 31,
            b: 40,
        };
        {
            let mut w = RowBlobWriter::new(&mut blob);
            w.begin_row(3);
            w.write_blank(5, None);
            w.write_blank(300, Some(bg));
            w.write_single_ascii(b'A', fg, Some(bg), WIRE_FLAG_BOLD);
            // Same style immediately after SingleAscii uses compact SAME_STYLE span.
            w.write_single_ascii(b'B', fg, Some(bg), WIRE_FLAG_BOLD);
            w.write_blank(2, None);
            // Same style preserved across Blank.
            w.write_span(b"hello", true, fg, Some(bg), WIRE_FLAG_BOLD);
            w.write_span("───".as_bytes(), false, fg, None, 0);
            w.write_cell("中", fg, Some(bg), WIRE_FLAG_BOLD, WireCellWidth::Wide);
            w.end_row();
        }

        let rows: Vec<(u16, Vec<BorrowedRun<'_>>)> = RowBlobIter::new(&blob)
            .map(|(y, runs)| (y, runs.collect()))
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, 3);
        let expected_flags = WIRE_FLAG_BOLD | WIRE_FLAG_HAS_EXPLICIT_BG;
        assert_eq!(
            rows[0].1,
            vec![
                BorrowedRun::Blank { count: 5, bg: None },
                BorrowedRun::Blank {
                    count: 300,
                    bg: Some(bg)
                },
                BorrowedRun::SingleAscii {
                    byte: b'A',
                    fg,
                    bg: Some(bg),
                    flags: expected_flags,
                },
                BorrowedRun::AsciiSpan {
                    bytes: b"B",
                    fg,
                    bg: Some(bg),
                    flags: expected_flags,
                },
                BorrowedRun::Blank { count: 2, bg: None },
                BorrowedRun::AsciiSpan {
                    bytes: b"hello",
                    fg,
                    bg: Some(bg),
                    flags: expected_flags,
                },
                BorrowedRun::Utf8Span {
                    text: "───",
                    fg,
                    bg: None,
                    flags: 0,
                },
                BorrowedRun::Cell {
                    text: "中",
                    fg,
                    bg: Some(bg),
                    flags: expected_flags,
                    width: WireCellWidth::Wide,
                },
            ]
        );
    }

    #[test]
    fn the_wrap_continuation_mark_survives_on_the_cell_that_has_it() {
        let mut blob = Vec::new();
        let fg = WireRgb { r: 1, g: 2, b: 3 };
        {
            let mut w = RowBlobWriter::new(&mut blob);
            w.begin_row(1);
            w.write_single_ascii(b'a', fg, None, WIRE_FLAG_WRAP_CONTINUATION);
            w.write_span(b"bc", true, fg, None, 0);
            w.end_row();
            // A blank first cell has no text to be a span of.
            w.begin_row(2);
            w.write_cell(
                "",
                fg,
                None,
                WIRE_FLAG_WRAP_CONTINUATION,
                WireCellWidth::Narrow,
            );
            w.end_row();
        }
        let rows: Vec<Vec<BorrowedRun<'_>>> = RowBlobIter::new(&blob)
            .map(|(_, runs)| runs.collect())
            .collect();
        assert_eq!(
            rows,
            vec![
                vec![
                    BorrowedRun::SingleAscii {
                        byte: b'a',
                        fg,
                        bg: None,
                        flags: WIRE_FLAG_WRAP_CONTINUATION,
                    },
                    BorrowedRun::AsciiSpan {
                        bytes: b"bc",
                        fg,
                        bg: None,
                        flags: 0,
                    },
                ],
                vec![BorrowedRun::Cell {
                    text: "",
                    fg,
                    bg: None,
                    flags: WIRE_FLAG_WRAP_CONTINUATION,
                    width: WireCellWidth::Narrow,
                }],
            ]
        );
    }

    #[test]
    fn truncated_or_corrupt_blob_terminates_without_panic() {
        let bad = [
            0x01,
            0x00,
            0x10,
            0x00,
            0x00,
            0x00,
            OP_SPAN_BASE | OP_SPAN_ASCII,
            1,
            2,
            3,
            2,
            0xFF,
            0xFE,
        ];
        for prefix in 0..=bad.len() {
            for (_, runs) in RowBlobIter::new(&bad[..prefix]) {
                let _ = runs.count();
            }
        }
    }
}
