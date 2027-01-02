//! Safe Rust wrapper around `libghostty-vt` for `iskra`.
//!
//! All `Terminal` and `RenderState` handles are intentionally `!Send` and `!Sync`,
//! matching `libghostty-vt`'s single-threaded ownership model.

// A panic in the daemon ends every session at once, so code it links never unwraps or panics
// (ADR-0017). Tests may; `clippy.toml` allows it there.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::print_stderr
)]

mod ffi;
mod image_files;
pub mod kitty_graphics;
mod kitty_placeholder;
pub mod osc133;
pub mod osc7501;
pub mod osc7502;

pub use kitty_graphics::{
    KittyGraphicsOptions, KittyImageFormat, KittyImageRef, KittyLayer, KittyPlacement,
};
pub use kitty_placeholder::KITTY_PLACEHOLDER;
pub use osc7501::{BlockedKind, ProgramStatusReport, ProgramStatusState};
pub use osc7502::{MarkId, TurnFormat, TurnMessage};

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};

use osc7501::{Cut, CutAt};

/// Scrollbar geometry for the active terminal screen (all units in physical rows).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Scrollbar {
    /// Total rows in scrollback + active screen.
    pub total: u64,
    /// 0-based screen row index of the top visible viewport row.
    pub offset: u64,
    /// Number of visible viewport rows.
    pub len: u64,
}

/// A single search match in absolute screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    /// 0-based absolute screen row (`0..scrollbar.total`).
    pub row: u64,
    /// Inclusive 0-based start column.
    pub start_col: u16,
    /// Inclusive 0-based end column.
    pub end_col: u16,
}

/// Collects matches in reading order and keeps at most `max` of them, the ones nearest to a
/// position, with room for both sides of it.
struct MatchesAround {
    at: (u64, u16),
    max: usize,
    before: std::collections::VecDeque<SearchMatch>,
    after: Vec<SearchMatch>,
    truncated: bool,
}

impl MatchesAround {
    fn new(at: (u64, u16), max: usize) -> Self {
        Self {
            at,
            max,
            before: std::collections::VecDeque::new(),
            after: Vec::new(),
            truncated: false,
        }
    }

    /// Returns `false` when no later match can be kept either.
    fn push(&mut self, m: SearchMatch) -> bool {
        if (m.row, m.start_col) < self.at {
            if self.before.len() == self.max {
                self.before.pop_front();
                self.truncated = true;
            }
            self.before.push_back(m);
            return true;
        }
        if self.after.len() >= self.max - self.before.len().min(self.max / 2) {
            self.truncated = true;
            return false;
        }
        self.after.push(m);
        true
    }

    fn finish(mut self) -> (Vec<SearchMatch>, bool) {
        let excess = (self.before.len() + self.after.len()).saturating_sub(self.max);
        self.truncated |= excess > 0;
        self.before.drain(..excess);
        let mut matches = Vec::from(self.before);
        matches.append(&mut self.after);
        (matches, self.truncated)
    }
}

/// A row as a search reads it, with the first and the last column of what each byte is in.
#[derive(Default)]
struct RowText {
    text: String,
    start_cols: Vec<u16>,
    end_cols: Vec<u16>,
}

/// Range selection geometry for `Terminal::extract_screen_range`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractMode {
    Char,
    Line,
    Block,
}

/// Inline UTF-8 cell text (up to 15 bytes on the stack, spilling to `Box<str>` only for
/// unusually long ZWJ/combining grapheme clusters). Same size as `String` (24 bytes) while
/// eliminating per-cell heap allocations across VT snapshots, wire decoding, and `Frame` storage.
#[derive(Clone)]
pub struct CellText(CellTextInner);

/// A command that printed something, found through its OSC 133 marks. Rows are absolute screen
/// rows; see [`Terminal::command_outputs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub prompt_row: u64,
    /// First and last row with output (inclusive).
    pub start_row: u64,
    pub end_row: u64,
    /// The command as typed, on one line and cut to a length fit for a list.
    pub command: String,
    /// The last line of the output, treated the same way.
    pub last_line: String,
}

/// What OSC 133 says the cell `gref` points at is: prompt, input or output.
fn cell_semantic_content(gref: &ffi::GhosttyGridRef) -> c_int {
    let mut sem: c_int = ffi::GHOSTTY_CELL_SEMANTIC_OUTPUT;
    let mut cell: ffi::GhosttyCell = 0;
    unsafe {
        if ffi::ghostty_grid_ref_cell(gref, &mut cell) == ffi::GHOSTTY_SUCCESS {
            let key = ffi::GHOSTTY_CELL_DATA_SEMANTIC_CONTENT;
            let mut val: *mut c_void = (&mut sem as *mut c_int).cast();
            let mut written: usize = 0;
            ffi::ghostty_cell_get_multi(cell, 1, &key, &mut val, &mut written);
        }
    }
    sem
}

/// `text` with every run of whitespace as one space, cut to 256 characters.
fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match joined.char_indices().nth(256) {
        Some((cut, _)) => joined[..cut].to_string(),
        None => joined,
    }
}

/// Bytes of text a cell holds without an allocation.
const INLINE_TEXT: usize = 14;

#[derive(Clone)]
enum CellTextInner {
    Inline {
        len: u8,
        buf: [u8; INLINE_TEXT],
    },
    /// Boxed twice for a pointer of one word: it is rare, and every cell pays for the size.
    Heap(Box<Box<str>>),
}

impl CellText {
    pub const fn empty() -> Self {
        Self(CellTextInner::Inline {
            len: 0,
            buf: [0; INLINE_TEXT],
        })
    }

    #[inline]
    pub const fn from_ascii_byte(b: u8) -> Self {
        debug_assert!(b < 0x80);
        if b >= 0x80 {
            return Self::empty();
        }
        let mut buf = [0u8; INLINE_TEXT];
        buf[0] = b;
        Self(CellTextInner::Inline { len: 1, buf })
    }

    #[inline]
    pub fn from_char(ch: char) -> Self {
        let mut buf = [0u8; INLINE_TEXT];
        let len = ch.encode_utf8(&mut buf).len() as u8;
        Self(CellTextInner::Inline { len, buf })
    }

    #[inline]
    pub fn from_str_slice(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_TEXT {
            let mut buf = [0u8; INLINE_TEXT];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self(CellTextInner::Inline {
                len: bytes.len() as u8,
                buf,
            })
        } else {
            Self(CellTextInner::Heap(Box::new(s.into())))
        }
    }

    #[inline]
    pub fn from_utf8_bytes(bytes: &[u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(s) => Self::from_str_slice(s),
            Err(_) => Self::from_str_slice(&String::from_utf8_lossy(bytes)),
        }
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            CellTextInner::Inline { len, buf } => {
                // SAFETY: `CellTextInner::Inline` is private and only ever constructed from valid
                // UTF-8 with `len <= INLINE_TEXT`.
                unsafe { std::str::from_utf8_unchecked(&buf[..*len as usize]) }
            }
            CellTextInner::Heap(s) => s,
        }
    }

    /// Fast-path accessor for row hashing: returns `(len, first_4_bytes_le)` when `len <= 4`
    /// (covering all empty cells and single UTF-8 scalar codepoints).
    #[inline]
    pub fn small_utf8_le(&self) -> Option<(u8, u32)> {
        match &self.0 {
            CellTextInner::Inline { len, buf } if *len <= 4 => {
                Some((*len, u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])))
            }
            _ => None,
        }
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        matches!(self.0, CellTextInner::Inline { len: 0, .. })
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            CellTextInner::Inline { len, .. } => *len as usize,
            CellTextInner::Heap(s) => s.len(),
        }
    }
}

impl Default for CellText {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl Deref for CellText {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for CellText {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for CellText {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // `Inline` is canonical (short text is never on the heap) and always zero-padded, so two `Inline` values
        // compare equal iff their length and whole buffer match.
        match (&self.0, &other.0) {
            (
                CellTextInner::Inline { len: l1, buf: b1 },
                CellTextInner::Inline { len: l2, buf: b2 },
            ) => l1 == l2 && b1 == b2,
            (CellTextInner::Heap(a), CellTextInner::Heap(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for CellText {}

impl PartialEq<str> for CellText {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CellText {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl Hash for CellText {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Debug for CellText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for CellText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl From<&str> for CellText {
    #[inline]
    fn from(s: &str) -> Self {
        Self::from_str_slice(s)
    }
}

impl From<String> for CellText {
    #[inline]
    fn from(s: String) -> Self {
        if s.len() <= INLINE_TEXT {
            Self::from_str_slice(&s)
        } else {
            Self(CellTextInner::Heap(Box::new(s.into_boxed_str())))
        }
    }
}

impl From<char> for CellText {
    #[inline]
    fn from(ch: char) -> Self {
        Self::from_char(ch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn to_f32_rgba(self, alpha: f32) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            alpha,
        ]
    }
}

impl From<ffi::GhosttyColorRgb> for Rgb {
    fn from(c: ffi::GhosttyColorRgb) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

impl From<Rgb> for ffi::GhosttyColorRgb {
    fn from(c: Rgb) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnderlineStyle {
    None = 0,
    Single = 1,
    Double = 2,
    Curly = 3,
    Dotted = 4,
    Dashed = 5,
}

impl UnderlineStyle {
    #[inline]
    pub const fn from_bits(bits: u16) -> Self {
        match bits {
            1 => Self::Single,
            2 => Self::Double,
            3 => Self::Curly,
            4 => Self::Dotted,
            5 => Self::Dashed,
            _ => Self::None,
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellWidth {
    Narrow = 0,
    Wide = 1,
    SpacerTail = 2,
    SpacerHead = 3,
}

impl CellWidth {
    #[inline]
    pub const fn from_bits(bits: u16) -> Self {
        match bits {
            1 => Self::Wide,
            2 => Self::SpacerTail,
            3 => Self::SpacerHead,
            _ => Self::Narrow,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorStyle {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorState {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub style: CursorStyle,
    pub color: Rgb,
}

/// Bitfield constants for [`Cell::flags`]. Bits `0..=9` and `12` match `iskra_proto::WIRE_FLAG_*`
/// 1:1 so wire flag conversion is a single bitmask (`flags & CELL_FLAG_WIRE_MASK`).
pub const CELL_FLAG_HAS_EXPLICIT_BG: u16 = 1 << 0;
pub const CELL_FLAG_BOLD: u16 = 1 << 1;
pub const CELL_FLAG_ITALIC: u16 = 1 << 2;
pub const CELL_FLAG_FAINT: u16 = 1 << 3;
pub const CELL_FLAG_INVISIBLE: u16 = 1 << 4;
pub const CELL_FLAG_STRIKETHROUGH: u16 = 1 << 5;
pub const CELL_FLAG_HAS_HYPERLINK: u16 = 1 << 6;
pub const CELL_FLAG_UNDERLINE_SHIFT: u16 = 7;
pub const CELL_FLAG_UNDERLINE_MASK: u16 = 0b111 << CELL_FLAG_UNDERLINE_SHIFT;
pub const CELL_FLAG_WIDTH_SHIFT: u16 = 10;
pub const CELL_FLAG_WIDTH_MASK: u16 = 0b11 << CELL_FLAG_WIDTH_SHIFT;
/// On a row's first cell: the row goes on from the one above, which soft-wrapped onto it. It
/// says something about the row, and sits on a cell so that it travels with the row's cells
/// (the wire, `row_copies`, the server's row shadow) and costs a row that did not wrap nothing.
pub const CELL_FLAG_WRAP_CONTINUATION: u16 = 1 << 12;
/// The underline has a color of its own (SGR 58), [`Cell::line`]. Only on underlined cells.
pub const CELL_FLAG_HAS_LINE_COLOR: u16 = 1 << 13;
pub const CELL_FLAG_WIRE_MASK: u16 =
    0x03FF | CELL_FLAG_WRAP_CONTINUATION | CELL_FLAG_HAS_LINE_COLOR;
pub const CELL_FLAG_LINE_DECOR_MASK: u16 =
    CELL_FLAG_STRIKETHROUGH | CELL_FLAG_HAS_HYPERLINK | CELL_FLAG_UNDERLINE_MASK;
const CELL_FLAG_HASH_STYLE_MASK: u16 =
    CELL_FLAG_BOLD | CELL_FLAG_ITALIC | CELL_FLAG_FAINT | CELL_FLAG_INVISIBLE;

/// Per-row decoration flags stored in [`Frame::row_decor_flags`].
pub const ROW_DECOR_BG: u8 = 1 << 0;
pub const ROW_DECOR_LINE: u8 = 1 << 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub text: CellText,
    pub fg: Rgb,
    pub bg: Rgb,
    /// The color of the underline with [`CELL_FLAG_HAS_LINE_COLOR`], black without it.
    pub line: Rgb,
    pub flags: u16,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 32);

impl Cell {
    #[inline]
    pub const fn blank(fg: Rgb, bg: Rgb, has_explicit_bg: bool) -> Self {
        Self {
            text: CellText::empty(),
            fg,
            bg,
            line: Rgb::new(0, 0, 0),
            flags: if has_explicit_bg {
                CELL_FLAG_HAS_EXPLICIT_BG
            } else {
                0
            },
        }
    }

    #[inline]
    pub const fn from_wire_flags(
        text: CellText,
        fg: Rgb,
        bg: Rgb,
        line: Rgb,
        wire_flags: u16,
        width: CellWidth,
    ) -> Self {
        Self {
            text,
            fg,
            bg,
            line: if wire_flags & CELL_FLAG_HAS_LINE_COLOR != 0 {
                line
            } else {
                Rgb::new(0, 0, 0)
            },
            flags: (wire_flags & CELL_FLAG_WIRE_MASK) | ((width as u16) << CELL_FLAG_WIDTH_SHIFT),
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub const fn pack_flags(
        has_explicit_bg: bool,
        bold: bool,
        italic: bool,
        faint: bool,
        invisible: bool,
        strikethrough: bool,
        has_hyperlink: bool,
        underline: UnderlineStyle,
        width: CellWidth,
    ) -> u16 {
        (if has_explicit_bg {
            CELL_FLAG_HAS_EXPLICIT_BG
        } else {
            0
        }) | (if bold { CELL_FLAG_BOLD } else { 0 })
            | (if italic { CELL_FLAG_ITALIC } else { 0 })
            | (if faint { CELL_FLAG_FAINT } else { 0 })
            | (if invisible { CELL_FLAG_INVISIBLE } else { 0 })
            | (if strikethrough {
                CELL_FLAG_STRIKETHROUGH
            } else {
                0
            })
            | (if has_hyperlink {
                CELL_FLAG_HAS_HYPERLINK
            } else {
                0
            })
            | ((underline as u16) << CELL_FLAG_UNDERLINE_SHIFT)
            | ((width as u16) << CELL_FLAG_WIDTH_SHIFT)
    }

    #[inline]
    pub const fn has_explicit_bg(&self) -> bool {
        (self.flags & CELL_FLAG_HAS_EXPLICIT_BG) != 0
    }

    #[inline]
    pub const fn bold(&self) -> bool {
        (self.flags & CELL_FLAG_BOLD) != 0
    }

    #[inline]
    pub const fn italic(&self) -> bool {
        (self.flags & CELL_FLAG_ITALIC) != 0
    }

    #[inline]
    pub const fn faint(&self) -> bool {
        (self.flags & CELL_FLAG_FAINT) != 0
    }

    #[inline]
    pub const fn invisible(&self) -> bool {
        (self.flags & CELL_FLAG_INVISIBLE) != 0
    }

    #[inline]
    pub const fn strikethrough(&self) -> bool {
        (self.flags & CELL_FLAG_STRIKETHROUGH) != 0
    }

    #[inline]
    pub const fn has_hyperlink(&self) -> bool {
        (self.flags & CELL_FLAG_HAS_HYPERLINK) != 0
    }

    #[inline]
    pub const fn underline(&self) -> UnderlineStyle {
        UnderlineStyle::from_bits(
            (self.flags & CELL_FLAG_UNDERLINE_MASK) >> CELL_FLAG_UNDERLINE_SHIFT,
        )
    }

    /// The color of the underline.
    #[inline]
    pub const fn line_color(&self) -> Rgb {
        if self.flags & CELL_FLAG_HAS_LINE_COLOR != 0 {
            self.line
        } else {
            self.fg
        }
    }

    #[inline]
    pub const fn width(&self) -> CellWidth {
        CellWidth::from_bits((self.flags & CELL_FLAG_WIDTH_MASK) >> CELL_FLAG_WIDTH_SHIFT)
    }

    /// Whether this cell, the first of its row, marks the row as going on from the one above
    /// ([`CELL_FLAG_WRAP_CONTINUATION`]).
    #[inline]
    pub const fn wrap_continuation(&self) -> bool {
        (self.flags & CELL_FLAG_WRAP_CONTINUATION) != 0
    }

    #[inline]
    pub const fn wire_flags(&self) -> u16 {
        self.flags & CELL_FLAG_WIRE_MASK
    }

    #[inline]
    pub const fn is_plain_blank(&self) -> bool {
        self.text.is_empty() && (self.flags & !CELL_FLAG_HAS_EXPLICIT_BG) == 0
    }

    #[inline]
    pub fn set_has_explicit_bg(&mut self, v: bool) {
        if v {
            self.flags |= CELL_FLAG_HAS_EXPLICIT_BG;
        } else {
            self.flags &= !CELL_FLAG_HAS_EXPLICIT_BG;
        }
    }

    #[inline]
    pub fn set_has_hyperlink(&mut self, v: bool) {
        if v {
            self.flags |= CELL_FLAG_HAS_HYPERLINK;
        } else {
            self.flags &= !CELL_FLAG_HAS_HYPERLINK;
        }
    }

    #[inline]
    pub fn set_bold(&mut self, v: bool) {
        if v {
            self.flags |= CELL_FLAG_BOLD;
        } else {
            self.flags &= !CELL_FLAG_BOLD;
        }
    }

    #[inline]
    pub fn set_italic(&mut self, v: bool) {
        if v {
            self.flags |= CELL_FLAG_ITALIC;
        } else {
            self.flags &= !CELL_FLAG_ITALIC;
        }
    }

    #[inline]
    pub fn set_faint(&mut self, v: bool) {
        if v {
            self.flags |= CELL_FLAG_FAINT;
        } else {
            self.flags &= !CELL_FLAG_FAINT;
        }
    }

    #[inline]
    pub fn set_invisible(&mut self, v: bool) {
        if v {
            self.flags |= CELL_FLAG_INVISIBLE;
        } else {
            self.flags &= !CELL_FLAG_INVISIBLE;
        }
    }

    #[inline]
    pub fn set_strikethrough(&mut self, v: bool) {
        if v {
            self.flags |= CELL_FLAG_STRIKETHROUGH;
        } else {
            self.flags &= !CELL_FLAG_STRIKETHROUGH;
        }
    }

    #[inline]
    pub fn set_underline(&mut self, u: UnderlineStyle) {
        self.flags =
            (self.flags & !CELL_FLAG_UNDERLINE_MASK) | ((u as u16) << CELL_FLAG_UNDERLINE_SHIFT);
    }

    #[inline]
    pub fn set_width(&mut self, w: CellWidth) {
        self.flags = (self.flags & !CELL_FLAG_WIDTH_MASK) | ((w as u16) << CELL_FLAG_WIDTH_SHIFT);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardLocation {
    Standard,
    Selection,
    Primary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressReport {
    pub state: ProgressState,
    /// `0..=100`, or `None` when omitted by the emitter (e.g. `Remove` / `Indeterminate`).
    pub progress: Option<u8>,
}

/// Side-effect events emitted synchronously by `libghostty-vt` during `vt_write`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    Bell,
    PwdChanged(Option<String>),
    ClipboardWrite {
        location: ClipboardLocation,
        text: String,
    },
    DesktopNotification {
        title: String,
        body: String,
    },
    ProgressReport(ProgressReport),
    /// Shell integration mark that a prompt starts (`OSC 133;A[;...] ST/BEL`). `mark` tracks the
    /// row it starts on, on the primary screen; the consumer releases it, as with `AgentTurn`.
    PromptStarted {
        mark: Option<MarkId>,
    },
    /// Shell integration mark that a command starts running (`OSC 133;C[;...] ST/BEL`). `mark`
    /// tracks the cursor's row at that point, usually the one below the command line; the
    /// consumer releases it. `run` is what iskra's shell integration calls this run of a command
    /// (`iskra=<id>`).
    CommandStarted {
        mark: Option<MarkId>,
        run: Option<String>,
    },
    /// Shell integration command-finished mark (`OSC 133;D[;<exit_code>] ST/BEL`).
    CommandFinished {
        exit_code: Option<i32>,
    },
    /// Standard Program Status Protocol report (`OSC 7501;<key>=<value>[:...] ST/BEL`).
    ProgramStatus(ProgramStatusReport),
    /// Agent Turn Protocol message (`OSC 7502;t=<type>:...`). A `Begin` carries a tracked mark of
    /// the cursor row at that point of the stream; the consumer must release it
    /// ([`Terminal::release_mark`]) when it no longer needs it.
    AgentTurn(TurnMessage),
    /// Terminal hard reset (`RIS`, `ESC c`). Consumers should abort any unfinished `OSC 7502` turn.
    TerminalReset,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub cols: u16,
    pub rows: u16,
    pub default_fg: Rgb,
    pub default_bg: Rgb,
    pub cursor: Option<CursorState>,
    pub cells: Vec<Cell>,
    /// Precomputed 64-bit visual content hashes per row, updated incrementally only for dirty rows
    /// so unchanged rows skip hashing during GUI text shaping.
    pub row_hashes: Vec<u64>,
    /// Per-row fast-skip decoration bitmask (`ROW_DECOR_BG` / `ROW_DECOR_LINE`), allowing the
    /// renderer to skip rows with no decorations and skip line-decor checks on bg-only rows.
    pub row_decor_flags: Vec<u8>,
    /// A new number whenever the frame changes, which no other frame has had: what is cached for
    /// one frame is never taken for another's.
    pub generation: u64,
}

fn next_generation() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// How many cells the terminal gives `c`: 0, 1 or 2.
pub fn cell_width(c: char) -> usize {
    // SAFETY: a pure function, defined for every number.
    usize::from(unsafe { ffi::ghostty_unicode_codepoint_width(c.into()) })
}

/// Fast non-cryptographic 64-bit visual hash and decoration bitmask for a single terminal row
/// in one pass (covering glyph text, foreground color, bold/italic/faint/invisible flags, width,
/// and `ROW_DECOR_BG` / `ROW_DECOR_LINE`).
#[inline]
pub fn hash_and_decor_row_cells(row_cells: &[Cell]) -> (u64, u8) {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = (row_cells.len() as u64).wrapping_mul(K);
    let mut decor_acc: u16 = 0;
    for c in row_cells {
        decor_acc |= c.flags;
        let fg_and_flags = u64::from(c.fg.r)
            | (u64::from(c.fg.g) << 8)
            | (u64::from(c.fg.b) << 16)
            | (u64::from(c.flags & CELL_FLAG_HASH_STYLE_MASK) << 23)
            | (u64::from(c.flags & CELL_FLAG_WIDTH_MASK) << 18);
        if let Some((len, w)) = c.text.small_utf8_le() {
            // `buf` is always zero-padded, so a single 32-bit LE load captures any 0..=4 byte
            // UTF-8 sequence branchlessly; pack with `fg_and_flags` into one 64-bit multiply.
            let word = fg_and_flags | (u64::from(len != 0) << 30) | (u64::from(w) << 32);
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        } else {
            let bytes = c.text.as_bytes();
            let mut acc = (bytes.len() as u64).wrapping_mul(K);
            for &b in bytes {
                acc = (acc.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
            }
            h = (h.rotate_left(5) ^ fg_and_flags).wrapping_mul(K);
            h = (h.rotate_left(5) ^ acc).wrapping_mul(K);
        }
    }
    let decor = (if (decor_acc & CELL_FLAG_HAS_EXPLICIT_BG) != 0 {
        ROW_DECOR_BG
    } else {
        0
    }) | (if (decor_acc & CELL_FLAG_LINE_DECOR_MASK) != 0 {
        ROW_DECOR_LINE
    } else {
        0
    });
    (h, decor)
}

/// Fast non-cryptographic 64-bit visual hash for a single terminal row (covering glyph text,
/// foreground color, bold/italic/faint/invisible flags, and cell width).
#[inline]
pub fn hash_row_cells(row_cells: &[Cell]) -> u64 {
    hash_and_decor_row_cells(row_cells).0
}

impl Frame {
    pub fn blank(cols: u16, rows: u16, default_fg: Rgb, default_bg: Rgb) -> Self {
        let cell = Cell::blank(default_fg, default_bg, false);
        let cells = vec![cell; cols as usize * rows as usize];
        let blank_hash = if cols > 0 {
            hash_row_cells(&cells[..cols as usize])
        } else {
            0
        };
        Self {
            cols,
            rows,
            default_fg,
            default_bg,
            cursor: None,
            cells,
            row_hashes: vec![blank_hash; rows as usize],
            row_decor_flags: vec![0; rows as usize],
            generation: next_generation(),
        }
    }

    /// The frame's content changed: see [`Self::generation`].
    pub fn mark_changed(&mut self) {
        self.generation = next_generation();
    }

    pub fn cell(&self, row: u16, col: u16) -> Option<&Cell> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        let idx = row as usize * self.cols as usize + col as usize;
        self.cells.get(idx)
    }

    /// Whether `row` goes on from the row above it, which soft-wrapped: the two are one line of
    /// what the program printed.
    pub fn row_continues_previous(&self, row: u16) -> bool {
        row > 0 && self.cell(row, 0).is_some_and(Cell::wrap_continuation)
    }

    #[inline]
    pub fn row_hash(&self, row: usize) -> u64 {
        self.row_hashes.get(row).copied().unwrap_or(0)
    }

    #[inline]
    pub fn row_decor_flags(&self, row: usize) -> u8 {
        self.row_decor_flags
            .get(row)
            .copied()
            .unwrap_or(ROW_DECOR_BG | ROW_DECOR_LINE)
    }

    #[inline]
    pub fn row_has_decor(&self, row: usize) -> bool {
        self.row_decor_flags(row) != 0
    }

    /// Recompute cached row hashes and decoration flags (useful after direct cell mutations in tests).
    pub fn refresh_row_metadata(&mut self) {
        let cols = self.cols as usize;
        let rows = self.rows as usize;
        self.row_hashes.resize(rows, 0);
        self.row_decor_flags.resize(rows, 0);
        for r in 0..rows {
            let slice = &self.cells[r * cols..(r + 1) * cols];
            let (hash, decor) = hash_and_decor_row_cells(slice);
            self.row_hashes[r] = hash;
            self.row_decor_flags[r] = decor;
        }
        self.mark_changed();
    }

    /// Copy row `src` over row `dst` (cells plus cached hash/decor metadata, so the copied row
    /// still hits the GUI's content-addressed shaping cache without rehashing).
    pub fn copy_row(&mut self, dst: usize, src: usize) {
        let cols = self.cols as usize;
        let rows = self.rows as usize;
        if dst == src || dst >= rows || src >= rows {
            return;
        }
        let (d, s) = (dst * cols, src * cols);
        if d < s {
            let (head, tail) = self.cells.split_at_mut(s);
            head[d..d + cols].clone_from_slice(&tail[..cols]);
        } else {
            let (head, tail) = self.cells.split_at_mut(d);
            tail[..cols].clone_from_slice(&head[s..s + cols]);
        }
        self.row_hashes[dst] = self.row_hashes[src];
        self.row_decor_flags[dst] = self.row_decor_flags[src];
    }

    pub fn apply_dirty_rows(&mut self, dirty: DirtyFrame) {
        let resized = self.cols != dirty.cols || self.rows != dirty.rows;
        self.cols = dirty.cols;
        self.rows = dirty.rows;
        self.default_fg = dirty.default_fg;
        self.default_bg = dirty.default_bg;
        self.cursor = dirty.cursor;

        let cols = self.cols as usize;
        let rows = self.rows as usize;
        let total = cols * rows;
        let need_blank_omitted = if resized || self.cells.len() != total {
            let blank = Cell::blank(self.default_fg, self.default_bg, false);
            self.cells.clear();
            self.cells.resize(total, blank);
            let blank_hash = if cols > 0 {
                hash_row_cells(&self.cells[..cols])
            } else {
                0
            };
            self.row_hashes.clear();
            self.row_hashes.resize(rows, blank_hash);
            self.row_decor_flags.clear();
            self.row_decor_flags.resize(rows, 0);
            false
        } else if dirty.full {
            if self.row_hashes.len() != rows || self.row_decor_flags.len() != rows {
                self.row_hashes.resize(rows, 0);
                self.row_decor_flags.resize(rows, 0);
            }
            true
        } else {
            if self.row_hashes.len() != rows || self.row_decor_flags.len() != rows {
                self.refresh_row_metadata();
            }
            for &(dst, src) in &dirty.row_copies {
                self.copy_row(dst as usize, src as usize);
            }
            false
        };

        // Stack bitset covering up to 512 rows (`MAX_TERM_ROWS`) so full frames skip the
        // redundant 600 KB clear+resize pass and only blank rows actually omitted from `dirty_rows`.
        let mut written_bits = [0u64; 8];
        let mut written_overflow: Vec<bool> = if need_blank_omitted && rows > 512 {
            vec![false; rows]
        } else {
            Vec::new()
        };

        for (row_idx, row_cells) in dirty.dirty_rows {
            let r = row_idx as usize;
            if r < rows && row_cells.len() == cols {
                let start = r * cols;
                for (dst, src) in self.cells[start..start + cols].iter_mut().zip(row_cells) {
                    *dst = src;
                }
                let (hash, decor) = hash_and_decor_row_cells(&self.cells[start..start + cols]);
                self.row_hashes[r] = hash;
                self.row_decor_flags[r] = decor;
                if need_blank_omitted {
                    if r < 512 {
                        written_bits[r >> 6] |= 1u64 << (r & 63);
                    } else {
                        written_overflow[r] = true;
                    }
                }
            }
        }

        if need_blank_omitted {
            let mut blank_hash: Option<u64> = None;
            for r in 0..rows {
                let was_written = if r < 512 {
                    (written_bits[r >> 6] & (1u64 << (r & 63))) != 0
                } else {
                    written_overflow[r]
                };
                if !was_written {
                    let start = r * cols;
                    let blank = Cell::blank(self.default_fg, self.default_bg, false);
                    for c in &mut self.cells[start..start + cols] {
                        *c = blank.clone();
                    }
                    let bh = *blank_hash.get_or_insert_with(|| {
                        if cols > 0 {
                            hash_row_cells(&self.cells[start..start + cols])
                        } else {
                            0
                        }
                    });
                    self.row_hashes[r] = bh;
                    self.row_decor_flags[r] = 0;
                }
            }
        }
        self.mark_changed();
    }
}

/// Incremental viewport snapshot containing only dirty rows (or all rows when `full == true`).
#[derive(Debug, Clone)]
pub struct DirtyFrame {
    pub cols: u16,
    pub rows: u16,
    pub default_fg: Rgb,
    pub default_bg: Rgb,
    pub cursor: Option<CursorState>,
    pub full: bool,
    /// `(dst, src)` whole-row copies from the receiver's previous state, applied in order and
    /// in place **before** `dirty_rows` (scroll reuse). Always empty when `full` is `true`.
    pub row_copies: Vec<(u16, u16)>,
    pub dirty_rows: Vec<(u16, Vec<Cell>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyState {
    Clean,
    Partial,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Release,
    Press,
    Repeat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
}

#[derive(Debug, Clone, Copy)]
pub struct MouseInput {
    pub action: MouseAction,
    pub button: Option<MouseButton>,
    pub mods: Mods,
    /// Surface-space position in pixels relative to the pane's top-left corner.
    pub x_px: f32,
    pub y_px: f32,
    pub any_button_pressed: bool,
}

/// Modifier bitmask matching `GHOSTTY_MODS_*`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods(pub u16);

impl Mods {
    pub const SHIFT: Self = Self(ffi::GHOSTTY_MODS_SHIFT);
    pub const CTRL: Self = Self(ffi::GHOSTTY_MODS_CTRL);
    pub const ALT: Self = Self(ffi::GHOSTTY_MODS_ALT);
    pub const SUPER: Self = Self(ffi::GHOSTTY_MODS_SUPER);
    pub const CAPS_LOCK: Self = Self(ffi::GHOSTTY_MODS_CAPS_LOCK);
    pub const NUM_LOCK: Self = Self(ffi::GHOSTTY_MODS_NUM_LOCK);
    pub const SHIFT_SIDE: Self = Self(ffi::GHOSTTY_MODS_SHIFT_SIDE);
    pub const CTRL_SIDE: Self = Self(ffi::GHOSTTY_MODS_CTRL_SIDE);
    pub const ALT_SIDE: Self = Self(ffi::GHOSTTY_MODS_ALT_SIDE);
    pub const SUPER_SIDE: Self = Self(ffi::GHOSTTY_MODS_SUPER_SIDE);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// Physical key codes matching `GhosttyKey` in `<ghostty/vt/key/event.h>`.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    Unidentified = 0,
    Backquote,
    Backslash,
    BracketLeft,
    BracketRight,
    Comma,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Equal,
    IntlBackslash,
    IntlRo,
    IntlYen,
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Minus,
    Period,
    Quote,
    Semicolon,
    Slash,

    AltLeft,
    AltRight,
    Backspace,
    CapsLock,
    ContextMenu,
    ControlLeft,
    ControlRight,
    Enter,
    MetaLeft,
    MetaRight,
    ShiftLeft,
    ShiftRight,
    Space,
    Tab,
    Convert,
    KanaMode,
    NonConvert,

    Delete,
    End,
    Help,
    Home,
    Insert,
    PageDown,
    PageUp,

    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,

    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadBackspace,
    NumpadClear,
    NumpadClearEntry,
    NumpadComma,
    NumpadDecimal,
    NumpadDivide,
    NumpadEnter,
    NumpadEqual,
    NumpadMemoryAdd,
    NumpadMemoryClear,
    NumpadMemoryRecall,
    NumpadMemoryStore,
    NumpadMemorySubtract,
    NumpadMultiply,
    NumpadParenLeft,
    NumpadParenRight,
    NumpadSubtract,
    NumpadSeparator,
    NumpadUp,
    NumpadDown,
    NumpadRight,
    NumpadLeft,
    NumpadBegin,
    NumpadHome,
    NumpadEnd,
    NumpadInsert,
    NumpadDelete,
    NumpadPageUp,
    NumpadPageDown,

    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    F25,
    Fn,
    FnLock,
    PrintScreen,
    ScrollLock,
    Pause,
}

impl Key {
    /// Convert a raw `GhosttyKey` `i32` discriminant back into `Key` safely.
    pub fn from_i32(v: i32) -> Self {
        if (0..=(Self::Pause as i32)).contains(&v) {
            // SAFETY: `Key` is `#[repr(i32)]` with contiguous discriminants `0..=Pause`.
            unsafe { std::mem::transmute::<i32, Self>(v) }
        } else {
            Self::Unidentified
        }
    }
}

#[derive(Debug, Clone)]
pub struct KeyInput<'a> {
    pub action: KeyAction,
    pub key: Key,
    pub mods: Mods,
    pub consumed_mods: Mods,
    pub composing: bool,
    pub utf8: Option<&'a str>,
    pub unshifted_codepoint: u32,
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    pub ansi_16: [Rgb; 16],
}

impl Theme {
    /// Returns `true` when the theme background has high perceived luminance (light theme).
    pub fn is_light(&self) -> bool {
        let luma = (0.2126 * self.background.r as f32
            + 0.7152 * self.background.g as f32
            + 0.0722 * self.background.b as f32)
            / 255.0;
        luma > 0.5
    }

    /// Kanagawa dark palette matching the user's Alacritty/Neovim theme.
    pub fn kanagawa() -> Self {
        Self {
            foreground: Rgb::new(0xdc, 0xd7, 0xba),
            background: Rgb::new(0x1f, 0x1f, 0x28),
            cursor: Rgb::new(0xc8, 0xc0, 0x93),
            ansi_16: [
                Rgb::new(0x09, 0x06, 0x18), // black
                Rgb::new(0xc3, 0x40, 0x43), // red
                Rgb::new(0x76, 0x94, 0x6a), // green
                Rgb::new(0xc0, 0xa3, 0x6e), // yellow
                Rgb::new(0x7e, 0x9c, 0xd8), // blue
                Rgb::new(0x95, 0x7f, 0xb8), // magenta
                Rgb::new(0x6a, 0x95, 0x89), // cyan
                Rgb::new(0xc8, 0xc0, 0x93), // white
                Rgb::new(0x72, 0x71, 0x69), // bright black
                Rgb::new(0xe8, 0x24, 0x24), // bright red
                Rgb::new(0x98, 0xbb, 0x6c), // bright green
                Rgb::new(0xe6, 0xc3, 0x84), // bright yellow
                Rgb::new(0x7f, 0xb4, 0xca), // bright blue
                Rgb::new(0x93, 0x8a, 0xa9), // bright magenta
                Rgb::new(0x7a, 0xa8, 0x9f), // bright cyan
                Rgb::new(0xdc, 0xd7, 0xba), // bright white
            ],
        }
    }
}

/// A tracked row owned by a `Terminal`, plus the screen (primary/alternate) it belongs to.
struct TrackedMark {
    raw: ffi::GhosttyTrackedGridRef,
    screen: c_int,
}

struct CallbackState {
    pty_writes: Vec<Vec<u8>>,
    events: Vec<TerminalEvent>,
    title_dirty: bool,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    color_scheme: c_int,
}

unsafe fn ghostty_str_to_lossy(s: ffi::GhosttyString) -> String {
    if s.ptr.is_null() || s.len == 0 {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(s.ptr, s.len) };
    String::from_utf8_lossy(bytes).into_owned()
}

extern "C" fn on_write_pty(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if userdata.is_null() || data.is_null() || len == 0 {
        return;
    }
    let state = unsafe { &mut *(*(userdata as *const UnsafeCell<CallbackState>)).get() };
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    state.pty_writes.push(slice.to_vec());
}

extern "C" fn on_bell(_terminal: ffi::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let state = unsafe { &mut *(*(userdata as *const UnsafeCell<CallbackState>)).get() };
    state.events.push(TerminalEvent::Bell);
}

extern "C" fn on_title_changed(_terminal: ffi::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let state = unsafe { &mut *(*(userdata as *const UnsafeCell<CallbackState>)).get() };
    state.title_dirty = true;
}

extern "C" fn on_pwd_changed(terminal: ffi::GhosttyTerminal, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let state = unsafe { &mut *(*(userdata as *const UnsafeCell<CallbackState>)).get() };
    let pwd = parse_terminal_pwd(terminal);
    state.events.push(TerminalEvent::PwdChanged(pwd));
}

extern "C" fn on_color_scheme(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    out_scheme: *mut c_int,
) -> bool {
    if out_scheme.is_null() {
        return false;
    }
    let scheme = if userdata.is_null() {
        ffi::GHOSTTY_COLOR_SCHEME_DARK
    } else {
        let state = unsafe { &*(*(userdata as *const UnsafeCell<CallbackState>)).get() };
        state.color_scheme
    };
    unsafe {
        *out_scheme = scheme;
    }
    true
}

extern "C" fn on_clipboard_write(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    write: *const ffi::GhosttyClipboardWrite,
) -> c_int {
    if userdata.is_null() || write.is_null() {
        return ffi::GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS;
    }
    let w = unsafe { &*write };
    if w.size < std::mem::size_of::<ffi::GhosttyClipboardWrite>() {
        return ffi::GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS;
    }
    let location = match w.location {
        ffi::GHOSTTY_CLIPBOARD_LOCATION_SELECTION => ClipboardLocation::Selection,
        ffi::GHOSTTY_CLIPBOARD_LOCATION_PRIMARY => ClipboardLocation::Primary,
        _ => ClipboardLocation::Standard,
    };
    let text = if w.contents.is_null() || w.contents_len == 0 {
        String::new()
    } else {
        let items = unsafe { std::slice::from_raw_parts(w.contents, w.contents_len) };
        let preferred = items
            .iter()
            .find(|c| {
                let mime = unsafe { ghostty_str_to_lossy(c.mime) };
                mime.eq_ignore_ascii_case("text/plain;charset=utf-8")
                    || mime.eq_ignore_ascii_case("text/plain")
                    || mime.is_empty()
            })
            .or_else(|| items.first());
        preferred
            .map(|c| unsafe { ghostty_str_to_lossy(c.data) })
            .unwrap_or_default()
    };
    let state = unsafe { &mut *(*(userdata as *const UnsafeCell<CallbackState>)).get() };
    state
        .events
        .push(TerminalEvent::ClipboardWrite { location, text });
    ffi::GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS
}

extern "C" fn on_desktop_notification(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    notif: *const ffi::GhosttyTerminalDesktopNotification,
) {
    if userdata.is_null() || notif.is_null() {
        return;
    }
    let n = unsafe { &*notif };
    if n.size < std::mem::size_of::<ffi::GhosttyTerminalDesktopNotification>() {
        return;
    }
    let title = unsafe { ghostty_str_to_lossy(n.title) };
    let body = unsafe { ghostty_str_to_lossy(n.body) };
    let state = unsafe { &mut *(*(userdata as *const UnsafeCell<CallbackState>)).get() };
    state
        .events
        .push(TerminalEvent::DesktopNotification { title, body });
}

extern "C" fn on_progress_report(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    report: *const ffi::GhosttyTerminalProgressReport,
) {
    if userdata.is_null() || report.is_null() {
        return;
    }
    let r = unsafe { &*report };
    if r.size < std::mem::size_of::<ffi::GhosttyTerminalProgressReport>() {
        return;
    }
    let state_kind = match r.state {
        ffi::GHOSTTY_TERMINAL_PROGRESS_STATE_SET => ProgressState::Set,
        ffi::GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR => ProgressState::Error,
        ffi::GHOSTTY_TERMINAL_PROGRESS_STATE_INDETERMINATE => ProgressState::Indeterminate,
        ffi::GHOSTTY_TERMINAL_PROGRESS_STATE_PAUSE => ProgressState::Pause,
        _ => ProgressState::Remove,
    };
    let progress = if r.progress >= 0 {
        Some((r.progress as u8).min(100))
    } else {
        None
    };
    let state = unsafe { &mut *(*(userdata as *const UnsafeCell<CallbackState>)).get() };
    state
        .events
        .push(TerminalEvent::ProgressReport(ProgressReport {
            state: state_kind,
            progress,
        }));
}

extern "C" fn on_xtversion(
    _terminal: ffi::GhosttyTerminal,
    _userdata: *mut c_void,
) -> ffi::GhosttyString {
    const VERSION: &[u8] = concat!("iskra ", env!("CARGO_PKG_VERSION")).as_bytes();
    ffi::GhosttyString {
        ptr: VERSION.as_ptr(),
        len: VERSION.len(),
    }
}

extern "C" fn on_size(
    _terminal: ffi::GhosttyTerminal,
    userdata: *mut c_void,
    out_size: *mut ffi::GhosttySizeReportSize,
) -> bool {
    if userdata.is_null() || out_size.is_null() {
        return false;
    }
    let state = unsafe { &*(*(userdata as *const UnsafeCell<CallbackState>)).get() };
    unsafe {
        *out_size = ffi::GhosttySizeReportSize {
            rows: state.rows,
            columns: state.cols,
            cell_width: state.cell_width_px,
            cell_height: state.cell_height_px,
        };
    }
    true
}

extern "C" fn on_device_attributes(
    _terminal: ffi::GhosttyTerminal,
    _userdata: *mut c_void,
    out_attrs: *mut ffi::GhosttyDeviceAttributes,
) -> bool {
    if out_attrs.is_null() {
        return false;
    }
    let mut features = [0u16; 64];
    features[0] = ffi::GHOSTTY_DA_FEATURE_ANSI_COLOR;
    features[1] = ffi::GHOSTTY_DA_FEATURE_CLIPBOARD;
    unsafe {
        *out_attrs = ffi::GhosttyDeviceAttributes {
            primary: ffi::GhosttyDeviceAttributesPrimary {
                conformance_level: ffi::GHOSTTY_DA_CONFORMANCE_VT220,
                features,
                num_features: 2,
            },
            secondary: ffi::GhosttyDeviceAttributesSecondary {
                device_type: ffi::GHOSTTY_DA_DEVICE_TYPE_VT220,
                firmware_version: 0,
                rom_cartridge: 0,
            },
            tertiary: ffi::GhosttyDeviceAttributesTertiary { unit_id: 0 },
        };
    }
    true
}

/// Maximum live tracked row marks per terminal (500 commands, 32 turns × 2 marks, headroom).
/// Bounds `libghostty-vt` tracked grid-ref bookkeeping against hostile `OSC 133` and `OSC 7502`
/// floods.
pub const MAX_TRACKED_MARKS: usize = 640;

/// Safe wrapper over `GhosttyTerminal` + `GhosttyRenderState` + `GhosttyKeyEncoder`.
///
/// Intentionally `!Send` / `!Sync`.
pub struct Terminal {
    raw: ffi::GhosttyTerminal,
    render_state: ffi::GhosttyRenderState,
    row_iter: ffi::GhosttyRenderStateRowIterator,
    row_cells: ffi::GhosttyRenderStateRowCells,
    key_encoder: ffi::GhosttyKeyEncoder,
    key_event: ffi::GhosttyKeyEvent,
    mouse_encoder: ffi::GhosttyMouseEncoder,
    mouse_event: ffi::GhosttyMouseEvent,
    /// Lazily created on first `kitty_placements` call; null until then.
    kitty_iter: ffi::GhosttyKittyGraphicsPlacementIterator,
    /// Stable heap pointer registered as `GHOSTTY_TERMINAL_OPT_USERDATA`. Stored behind
    /// `NonNull<UnsafeCell<_>>` (never moved as a `Box` after registration, and never borrowed
    /// across FFI calls) so `libghostty-vt` callbacks do not violate Rust's `noalias` rules.
    callbacks: NonNull<UnsafeCell<CallbackState>>,
    osc7501: osc7501::Osc7501Scanner,
    /// Checks the files that Kitty graphics commands name before the library opens them.
    image_files: image_files::ImageFiles,
    /// `true` if `CSI ? 2026 l` (synchronized output end) was seen since the last
    /// [`Terminal::take_saw_dec2026_end`] call.
    saw_dec2026_end: bool,
    /// Mode 2048 (in-band size reports) as it stood after the last `vt_write`.
    in_band_resize: bool,
    /// Reusable `GhosttyRenderStateColors` buffer (784 B) avoiding per-snapshot zero-init.
    cached_colors: ffi::GhosttyRenderStateColors,
    /// Where the scanner cut the chunk being written (reused buffer).
    cuts: Vec<Cut>,
    /// Tracked rows handed out by [`Terminal::mark_cursor_row`], keyed by id.
    marks: HashMap<MarkId, TrackedMark>,
    next_mark: u64,
    /// Cursor of the last snapshot handed out by `snapshot_dirty`/`snapshot_header`.
    /// `libghostty-vt` does not mark the render state dirty for cursor-only changes (a bare
    /// `CSI C`, DECTCEM, DECSCUSR), so these are detected by comparing against this.
    last_cursor: Option<CursorState>,
    /// Default foreground and background of that snapshot. Programs change them (`OSC 10`, `OSC 11`,
    /// `CSI ? 5 h`) without the library marking the rows dirty that are drawn in them.
    last_defaults: Option<(Rgb, Rgb)>,
    /// The text of the whole screen as the last search read it, until the screen changes: each key
    /// typed in a search looks through it again.
    searched: Option<String>,
    /// The last mouse report, not to write the same motion again. The encoder has an option for
    /// that, but forgets the last cell whenever it is told the modes or the size.
    last_mouse_report: Vec<u8>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl Terminal {
    pub fn new(cols: u16, rows: u16, cell_width_px: u32, cell_height_px: u32) -> Result<Self, i32> {
        Self::new_with_config(
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            &Theme::kanagawa(),
            100_000,
        )
    }

    pub fn new_with_config(
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        theme: &Theme,
        scrollback_lines: usize,
    ) -> Result<Self, i32> {
        let mut raw = ptr::null_mut();
        let res = unsafe { ffi::ghostty_terminal_new(ptr::null(), &mut raw, cols, rows) };
        if res != ffi::GHOSTTY_SUCCESS {
            return Err(res);
        }

        let mut render_state = ptr::null_mut();
        let res = unsafe { ffi::ghostty_render_state_new(ptr::null(), &mut render_state) };
        if res != ffi::GHOSTTY_SUCCESS {
            unsafe { ffi::ghostty_terminal_free(raw) };
            return Err(res);
        }

        let mut row_iter = ptr::null_mut();
        let res = unsafe { ffi::ghostty_render_state_row_iterator_new(ptr::null(), &mut row_iter) };
        if res != ffi::GHOSTTY_SUCCESS {
            unsafe {
                ffi::ghostty_render_state_free(render_state);
                ffi::ghostty_terminal_free(raw);
            }
            return Err(res);
        }

        let mut row_cells = ptr::null_mut();
        let res = unsafe { ffi::ghostty_render_state_row_cells_new(ptr::null(), &mut row_cells) };
        if res != ffi::GHOSTTY_SUCCESS {
            unsafe {
                ffi::ghostty_render_state_row_iterator_free(row_iter);
                ffi::ghostty_render_state_free(render_state);
                ffi::ghostty_terminal_free(raw);
            }
            return Err(res);
        }

        let mut key_encoder = ptr::null_mut();
        let res = unsafe { ffi::ghostty_key_encoder_new(ptr::null(), &mut key_encoder) };
        if res != ffi::GHOSTTY_SUCCESS {
            unsafe {
                ffi::ghostty_render_state_row_cells_free(row_cells);
                ffi::ghostty_render_state_row_iterator_free(row_iter);
                ffi::ghostty_render_state_free(render_state);
                ffi::ghostty_terminal_free(raw);
            }
            return Err(res);
        }

        let mut key_event = ptr::null_mut();
        let res = unsafe { ffi::ghostty_key_event_new(ptr::null(), &mut key_event) };
        if res != ffi::GHOSTTY_SUCCESS {
            unsafe {
                ffi::ghostty_key_encoder_free(key_encoder);
                ffi::ghostty_render_state_row_cells_free(row_cells);
                ffi::ghostty_render_state_row_iterator_free(row_iter);
                ffi::ghostty_render_state_free(render_state);
                ffi::ghostty_terminal_free(raw);
            }
            return Err(res);
        }

        let mut mouse_encoder = ptr::null_mut();
        let res = unsafe { ffi::ghostty_mouse_encoder_new(ptr::null(), &mut mouse_encoder) };
        if res != ffi::GHOSTTY_SUCCESS {
            unsafe {
                ffi::ghostty_key_event_free(key_event);
                ffi::ghostty_key_encoder_free(key_encoder);
                ffi::ghostty_render_state_row_cells_free(row_cells);
                ffi::ghostty_render_state_row_iterator_free(row_iter);
                ffi::ghostty_render_state_free(render_state);
                ffi::ghostty_terminal_free(raw);
            }
            return Err(res);
        }

        let mut mouse_event = ptr::null_mut();
        let res = unsafe { ffi::ghostty_mouse_event_new(ptr::null(), &mut mouse_event) };
        if res != ffi::GHOSTTY_SUCCESS {
            unsafe {
                ffi::ghostty_mouse_encoder_free(mouse_encoder);
                ffi::ghostty_key_event_free(key_event);
                ffi::ghostty_key_encoder_free(key_encoder);
                ffi::ghostty_render_state_row_cells_free(row_cells);
                ffi::ghostty_render_state_row_iterator_free(row_iter);
                ffi::ghostty_render_state_free(render_state);
                ffi::ghostty_terminal_free(raw);
            }
            return Err(res);
        }
        let callbacks = NonNull::from(Box::leak(Box::new(UnsafeCell::new(CallbackState {
            pty_writes: Vec::new(),
            events: Vec::new(),
            title_dirty: false,
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            color_scheme: if theme.is_light() {
                ffi::GHOSTTY_COLOR_SCHEME_LIGHT
            } else {
                ffi::GHOSTTY_COLOR_SCHEME_DARK
            },
        }))));
        let userdata_ptr: *const c_void = callbacks.as_ptr().cast();
        unsafe {
            ffi::ghostty_terminal_set(raw, ffi::GHOSTTY_TERMINAL_OPT_USERDATA, userdata_ptr);
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                on_write_pty as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_BELL,
                on_bell as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
                on_title_changed as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_PWD_CHANGED,
                on_pwd_changed as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_XTVERSION,
                on_xtversion as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_SIZE,
                on_size as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                on_color_scheme as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_DEVICE_ATTRIBUTES,
                on_device_attributes as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                on_clipboard_write as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                on_desktop_notification as *const c_void,
            );
            ffi::ghostty_terminal_set(
                raw,
                ffi::GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
                on_progress_report as *const c_void,
            );

            ffi::ghostty_terminal_resize(raw, cols, rows, cell_width_px, cell_height_px);
        }

        let mut term = Self {
            raw,
            render_state,
            row_iter,
            row_cells,
            key_encoder,
            key_event,
            mouse_encoder,
            mouse_event,
            kitty_iter: ptr::null_mut(),
            callbacks,
            osc7501: osc7501::Osc7501Scanner::default(),
            saw_dec2026_end: false,
            in_band_resize: false,
            image_files: image_files::ImageFiles::new(),
            cached_colors: ffi::GhosttyRenderStateColors::default(),
            cuts: Vec::new(),
            marks: HashMap::new(),
            next_mark: 0,
            last_cursor: None,
            last_defaults: None,
            searched: None,
            last_mouse_report: Vec::new(),
            _not_send_sync: PhantomData,
        };
        term.set_scrollback_lines(scrollback_lines);
        term.set_theme(theme);
        term.set_kitty_graphics(&KittyGraphicsOptions::default());
        Ok(term)
    }

    #[inline]
    fn callbacks_ref(&self) -> &CallbackState {
        // SAFETY: `Terminal` is `!Send`/`!Sync` and callers never hold this reference across a
        // `libghostty-vt` FFI call that can invoke callbacks.
        unsafe { &*self.callbacks.as_ref().get() }
    }

    #[inline]
    fn callbacks_mut(&mut self) -> &mut CallbackState {
        // SAFETY: `Terminal` is `!Send`/`!Sync` and callers never hold this reference across a
        // `libghostty-vt` FFI call that can invoke callbacks.
        unsafe { &mut *self.callbacks.as_ref().get() }
    }

    /// Keep up to `max_lines` rows of scrollback, give or take a page of them; 0 keeps none.
    pub fn set_scrollback_lines(&mut self, max_lines: usize) {
        self.searched = None;
        // libghostty applies whichever limit is reached first, and its default one on bytes is
        // 10 kB: a few hundred rows. NULL removes it, so the line limit is the one that counts.
        // Only zero bytes turns scrollback off.
        let no_bytes: usize = 0;
        let max_bytes: *const usize = if max_lines == 0 {
            &no_bytes
        } else {
            ptr::null()
        };
        unsafe {
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES,
                (&max_lines as *const usize).cast(),
            );
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                max_bytes.cast(),
            );
        }
    }

    /// Leaves a report in [`Self::take_pty_writes`] for a program that asked to be told when the
    /// terminal turns light or dark.
    pub fn set_theme(&mut self, theme: &Theme) {
        let scheme = if theme.is_light() {
            ffi::GHOSTTY_COLOR_SCHEME_LIGHT
        } else {
            ffi::GHOSTTY_COLOR_SCHEME_DARK
        };
        let turned = self.callbacks_mut().color_scheme != scheme;
        self.callbacks_mut().color_scheme = scheme;
        if turned && self.mode_enabled(ffi::GHOSTTY_MODE_COLOR_SCHEME_REPORT) {
            let report: &[u8] = if theme.is_light() {
                b"\x1b[?997;2n"
            } else {
                b"\x1b[?997;1n"
            };
            self.callbacks_mut().pty_writes.push(report.to_vec());
        }
        let fg: ffi::GhosttyColorRgb = theme.foreground.into();
        let bg: ffi::GhosttyColorRgb = theme.background.into();
        let cursor: ffi::GhosttyColorRgb = theme.cursor.into();
        let mut palette = [ffi::GhosttyColorRgb::default(); 256];
        unsafe {
            ffi::ghostty_color_palette_default(palette.as_mut_ptr());
        }
        for (i, c) in theme.ansi_16.iter().enumerate() {
            palette[i] = (*c).into();
        }
        unsafe {
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
                (&fg as *const ffi::GhosttyColorRgb).cast(),
            );
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
                (&bg as *const ffi::GhosttyColorRgb).cast(),
            );
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
                (&cursor as *const ffi::GhosttyColorRgb).cast(),
            );
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
                palette.as_ptr().cast(),
            );
        }
    }

    /// Returns whether `CSI ? 2026 l` (synchronized output end) was seen during recent `vt_write`
    /// calls, clearing the latch.
    #[inline]
    pub fn take_saw_dec2026_end(&mut self) -> bool {
        std::mem::take(&mut self.saw_dec2026_end)
    }

    pub fn vt_write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.searched = None;
        self.parse(bytes);
        self.keep_size();
        self.report_size_if_in_band_resize_was_set();
    }

    /// `CSI ? 3 h` with mode 40 set makes the library's grid 132 columns wide. The pane is as wide as
    /// its rectangle, and everything that reads cells goes by that.
    fn keep_size(&mut self) {
        let mut now: u16 = 0;
        let res = unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_COLS,
                (&raw mut now).cast(),
            )
        };
        let cb = self.callbacks_mut();
        let (cols, rows, cell_w, cell_h) = (cb.cols, cb.rows, cb.cell_width_px, cb.cell_height_px);
        if res == ffi::GHOSTTY_SUCCESS && now != cols {
            self.resize(cols, rows, cell_w, cell_h);
        }
    }

    fn format_in_band_size_report(rows: u32, cols: u32, cell_h: u32, cell_w: u32) -> Vec<u8> {
        format!(
            "\x1b[48;{rows};{cols};{};{}t",
            rows.saturating_mul(cell_h),
            cols.saturating_mul(cell_w),
        )
        .into_bytes()
    }

    /// Reconcile `self.in_band_resize` with `libghostty-vt` after `parse` (e.g. after DECSTR
    /// soft reset) and emit a size report if `libghostty-vt` enabled mode 2048 via a sequence the
    /// pre-parse scanner did not recognize.
    fn report_size_if_in_band_resize_was_set(&mut self) {
        let on = self.mode_enabled(ffi::GHOSTTY_MODE_IN_BAND_RESIZE);
        if on && !self.in_band_resize {
            let cb = self.callbacks_mut();
            let report = Self::format_in_band_size_report(
                u32::from(cb.rows),
                u32::from(cb.cols),
                cb.cell_height_px,
                cb.cell_width_px,
            );
            cb.pty_writes.push(report);
        }
        self.in_band_resize = on;
    }

    fn parse(&mut self, bytes: &[u8]) {
        // Single SIMD `memchr2` pass scanning OSC 7501/7502, OSC 133;D, ESC c, CSI ? 2026 l, and
        // CSI ? 2048 h/l BEFORE `ghostty_terminal_vt_write` so capability probes (`OSC 7501;? ST`
        // or `CSI ? 2048 h`) followed by a DA1 query (`CSI c`) in the same write emit their replies
        // before DA1, and same-chunk off/on mode-2048 toggles are not lost.
        {
            let cb = unsafe { &mut *self.callbacks.as_ref().get() };
            let (rows, cols, cell_h, cell_w) = (
                u32::from(cb.rows),
                u32::from(cb.cols),
                cb.cell_height_px,
                cb.cell_width_px,
            );
            if self.osc7501.feed(
                bytes,
                &mut cb.events,
                &mut cb.pty_writes,
                &mut self.cuts,
                &mut self.in_band_resize,
                || Self::format_in_band_size_report(rows, cols, cell_h, cell_w),
            ) {
                self.saw_dec2026_end = true;
            }
        }
        if self.cuts.is_empty() {
            self.feed_vt(bytes);
            return;
        }
        // Most of these mark the cursor row as it is right after a sequence, so feed the VT up to
        // each cut, act on it, then continue with the rest of the chunk.
        let cuts = std::mem::take(&mut self.cuts);
        let mut done = 0usize;
        let mut not_ours = Vec::new();
        for cut in &cuts {
            let upto = cut.offset.min(bytes.len());
            if upto > done {
                self.feed_vt(&bytes[done..upto]);
                done = upto;
            }
            let event_index = match cut.at {
                CutAt::Mark(event_index) => event_index,
                CutAt::EraseScrollback => {
                    self.drop_scrollback_marks();
                    continue;
                }
                CutAt::Reset => {
                    self.restore_kitty_graphics();
                    continue;
                }
            };
            let alternate = self.is_alternate_screen();
            match self.callbacks_mut().events.get(event_index) {
                // A shell inside a full-screen program (tmux) says nothing about the command that
                // runs in the pane, which is that program.
                Some(
                    TerminalEvent::PromptStarted { .. }
                    | TerminalEvent::CommandStarted { .. }
                    | TerminalEvent::CommandFinished { .. },
                ) if alternate => {
                    not_ours.push(event_index);
                    continue;
                }
                Some(TerminalEvent::CommandFinished { .. }) => continue,
                _ => {}
            }
            // Per `agent-turn-protocol.md`, do not record marks while the alternate screen is active.
            let mark = if alternate || self.marks.len() >= MAX_TRACKED_MARKS {
                None
            } else {
                self.mark_cursor_row()
            };
            let matched_slot = match self.callbacks_mut().events.get_mut(event_index) {
                Some(
                    TerminalEvent::AgentTurn(TurnMessage::Begin { mark: slot, .. })
                    | TerminalEvent::AgentTurn(TurnMessage::End { mark: slot, .. })
                    | TerminalEvent::PromptStarted { mark: slot }
                    | TerminalEvent::CommandStarted { mark: slot, .. },
                ) => {
                    *slot = mark;
                    true
                }
                _ => false,
            };
            if !matched_slot && let Some(m) = mark {
                self.release_mark(m);
            }
        }
        if done < bytes.len() {
            self.feed_vt(&bytes[done..]);
        }
        for index in not_ours.into_iter().rev() {
            self.callbacks_mut().events.remove(index);
        }
        self.cuts = cuts;
        self.cuts.clear();
    }

    /// Let go of the marks in the scrollback of the active screen, which is about to be erased: the
    /// library moves them to the first row that is left instead.
    fn drop_scrollback_marks(&mut self) {
        let screen = self.active_screen();
        let erased: Vec<MarkId> = self
            .marks
            .iter()
            .filter(|(_, mark)| mark.screen == screen)
            .filter(|(_, mark)| {
                let mut at = ffi::GhosttyPointCoordinate::default();
                let res = unsafe {
                    ffi::ghostty_tracked_grid_ref_point(
                        mark.raw,
                        ffi::GHOSTTY_POINT_TAG_ACTIVE,
                        &mut at,
                    )
                };
                res != ffi::GHOSTTY_SUCCESS
            })
            .map(|(&id, _)| id)
            .collect();
        for id in erased {
            self.release_mark(id);
        }
    }

    /// Whether the terminal is currently displaying the alternate screen buffer.
    pub fn is_alternate_screen(&self) -> bool {
        self.active_screen() != ffi::GHOSTTY_TERMINAL_SCREEN_PRIMARY
    }

    fn active_screen(&self) -> c_int {
        let mut screen: c_int = ffi::GHOSTTY_TERMINAL_SCREEN_PRIMARY;
        unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,
                (&mut screen as *mut c_int).cast(),
            );
        }
        screen
    }

    /// Start tracking the row the cursor is on. The mark follows that row through scrolling,
    /// scrollback pruning and reflow. Release it with [`Self::release_mark`].
    pub fn mark_cursor_row(&mut self) -> Option<MarkId> {
        let y = self.cursor_active_row()?;
        self.mark_active_row(y)
    }

    /// Cursor row within the active area (0-based).
    pub fn cursor_active_row(&self) -> Option<u16> {
        self.cursor_data(ffi::GHOSTTY_TERMINAL_DATA_CURSOR_Y)
    }

    fn cursor_data(&self, data: c_int) -> Option<u16> {
        let mut at: u16 = 0;
        let res =
            unsafe { ffi::ghostty_terminal_get(self.raw, data, (&mut at as *mut u16).cast()) };
        (res == ffi::GHOSTTY_SUCCESS).then_some(at)
    }

    /// Whether something is typed at the prompt the cursor is in. Only a shell that marks its
    /// input (`OSC 133;B`) is known to have any.
    pub fn has_input_at_prompt(&self) -> bool {
        const MAX_ROWS: u64 = 32;
        let (Some(x), Some(y)) = (
            self.cursor_data(ffi::GHOSTTY_TERMINAL_DATA_CURSOR_X),
            self.cursor_active_row(),
        ) else {
            return false;
        };
        let screen = self.scrollbar();
        let cursor_row = screen.total.saturating_sub(screen.len) + u64::from(y);
        let first = cursor_row.saturating_sub(MAX_ROWS);
        let Some(prompt_row) = self.prev_prompt_row_bounded(cursor_row, first) else {
            return false;
        };
        (prompt_row..=cursor_row).any(|row| {
            let Some(mut gref) = self.row_grid_ref(row) else {
                return false;
            };
            // What comes after the cursor may be a right prompt, which counts as input too. The
            // cell under it is typed text that the cursor was moved back over.
            let end = if row == cursor_row {
                x
            } else {
                self.callbacks_ref().cols
            };
            let mut is_input = |x: u16| {
                gref.x = x;
                cell_semantic_content(&gref) == ffi::GHOSTTY_CELL_SEMANTIC_INPUT
            };
            (0..end).any(&mut is_input)
                || (row == cursor_row
                    && is_input(x)
                    && self
                        .read_screen_row_cells(row)
                        .and_then(|cells| cells.into_iter().nth(x.into()))
                        .is_some_and(|(text, _)| !text.as_str().trim().is_empty()))
        })
    }

    /// Start tracking row `y` of the active area (see [`Self::mark_cursor_row`]).
    pub fn mark_active_row(&mut self, y: u16) -> Option<MarkId> {
        self.mark_point_row(ffi::GHOSTTY_POINT_TAG_ACTIVE, u32::from(y))
    }

    /// Start tracking the absolute screen row `row` (see [`Self::mark_cursor_row`]).
    pub fn mark_screen_row(&mut self, row: u64) -> Option<MarkId> {
        self.mark_point_row(ffi::GHOSTTY_POINT_TAG_SCREEN, u32::try_from(row).ok()?)
    }

    fn mark_point_row(&mut self, tag: c_int, y: u32) -> Option<MarkId> {
        if self.marks.len() >= MAX_TRACKED_MARKS {
            return None;
        }
        let point = ffi::GhosttyPoint {
            tag,
            value: ffi::GhosttyPointValue {
                coordinate: ffi::GhosttyPointCoordinate { x: 0, y },
            },
        };
        let mut tracked: ffi::GhosttyTrackedGridRef = ptr::null_mut();
        let res = unsafe { ffi::ghostty_terminal_grid_ref_track(self.raw, point, &mut tracked) };
        if res != ffi::GHOSTTY_SUCCESS || tracked.is_null() {
            return None;
        }
        let id = MarkId(self.next_mark);
        self.next_mark += 1;
        self.marks.insert(
            id,
            TrackedMark {
                raw: tracked,
                screen: self.active_screen(),
            },
        );
        Some(id)
    }

    /// Absolute screen row (as used by [`Self::scrollbar`] and copy-mode coordinates) of a mark,
    /// or `None` if its row was discarded or erased, or it belongs to the screen that is not active.
    pub fn mark_row(&self, id: MarkId) -> Option<u64> {
        let mark = self.marks.get(&id)?;
        if mark.screen != self.active_screen() {
            return None;
        }
        let mut out = ffi::GhosttyPointCoordinate::default();
        let res = unsafe {
            ffi::ghostty_tracked_grid_ref_point(mark.raw, ffi::GHOSTTY_POINT_TAG_SCREEN, &mut out)
        };
        (res == ffi::GHOSTTY_SUCCESS).then_some(u64::from(out.y))
    }

    /// Row of a mark counted from the top of the viewport: past its height when the mark is below
    /// it, `None` when it is above it or [`Self::mark_row`] has none. Cheaper than that one for a
    /// row in or near the viewport, which it is counted from.
    pub fn mark_viewport_row(&self, id: MarkId) -> Option<u32> {
        let mark = self.marks.get(&id)?;
        if mark.screen != self.active_screen() {
            return None;
        }
        let mut out = ffi::GhosttyPointCoordinate::default();
        let res = unsafe {
            ffi::ghostty_tracked_grid_ref_point(mark.raw, ffi::GHOSTTY_POINT_TAG_VIEWPORT, &mut out)
        };
        (res == ffi::GHOSTTY_SUCCESS).then_some(out.y)
    }

    /// Whether a mark's row is one where a prompt starts (`OSC 133;A`). A row that was wiped is
    /// not, also with the prompt drawn there again. `None` where [`Self::mark_row`] has none.
    pub fn mark_starts_prompt(&self, id: MarkId) -> Option<bool> {
        let mark = self.marks.get(&id)?;
        if mark.screen != self.active_screen() {
            return None;
        }
        let mut gref = ffi::GhosttyGridRef::default();
        let res = unsafe { ffi::ghostty_tracked_grid_ref_snapshot(mark.raw, &mut gref) };
        (res == ffi::GHOSTTY_SUCCESS)
            .then(|| Self::semantic_prompt(&gref) == ffi::GHOSTTY_ROW_SEMANTIC_PROMPT)
    }

    /// Stop tracking a mark. Unknown ids are ignored.
    pub fn release_mark(&mut self, id: MarkId) {
        if let Some(mark) = self.marks.remove(&id) {
            unsafe { ffi::ghostty_tracked_grid_ref_free(mark.raw) };
        }
    }

    /// Number of live marks (for tests and leak checks).
    pub fn mark_count(&self) -> usize {
        self.marks.len()
    }

    pub fn take_pty_writes(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.callbacks_mut().pty_writes)
    }

    pub fn take_events(&mut self) -> Vec<TerminalEvent> {
        std::mem::take(&mut self.callbacks_mut().events)
    }

    pub fn viewport_active(&self) -> bool {
        let mut active = true;
        let res = unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_VIEWPORT_ACTIVE,
                (&mut active as *mut bool).cast(),
            )
        };
        res != ffi::GHOSTTY_SUCCESS || active
    }

    /// Look up the OSC 8 hyperlink URI at a 0-based viewport `(col, row)` cell, if present.
    pub fn hyperlink_at_viewport(&self, col: u16, row: u16) -> Option<String> {
        self.hyperlink_at(ffi::GHOSTTY_POINT_TAG_VIEWPORT, col, u32::from(row))
    }

    /// Look up the OSC 8 hyperlink URI at column `col` of the absolute screen row `row` (as used
    /// by [`Self::scrollbar`]), if present. Unlike [`Self::hyperlink_at_viewport`] it does not
    /// depend on where the viewport is.
    pub fn hyperlink_at_screen(&self, col: u16, row: u64) -> Option<String> {
        self.hyperlink_at(ffi::GHOSTTY_POINT_TAG_SCREEN, col, u32::try_from(row).ok()?)
    }

    fn hyperlink_at(&self, tag: c_int, col: u16, row: u32) -> Option<String> {
        let point = ffi::GhosttyPoint {
            tag,
            value: ffi::GhosttyPointValue {
                coordinate: ffi::GhosttyPointCoordinate { x: col, y: row },
            },
        };
        let mut gref = ffi::GhosttyGridRef::default();
        let res = unsafe { ffi::ghostty_terminal_grid_ref(self.raw, point, &mut gref) };
        if res != ffi::GHOSTTY_SUCCESS {
            return None;
        }
        let mut buf = [0u8; 256];
        let mut out_len: usize = 0;
        let res = unsafe {
            ffi::ghostty_grid_ref_hyperlink_uri(&gref, buf.as_mut_ptr(), buf.len(), &mut out_len)
        };
        if res == ffi::GHOSTTY_SUCCESS {
            let n = out_len.min(buf.len());
            if n == 0 {
                None
            } else {
                Some(String::from_utf8_lossy(&buf[..n]).into_owned())
            }
        } else if res == ffi::GHOSTTY_OUT_OF_SPACE && out_len > 0 {
            let mut dyn_buf = vec![0u8; out_len];
            let mut written: usize = 0;
            let res2 = unsafe {
                ffi::ghostty_grid_ref_hyperlink_uri(
                    &gref,
                    dyn_buf.as_mut_ptr(),
                    dyn_buf.len(),
                    &mut written,
                )
            };
            let n = written.min(dyn_buf.len());
            if res2 == ffi::GHOSTTY_SUCCESS && n > 0 {
                Some(String::from_utf8_lossy(&dyn_buf[..n]).into_owned())
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Jump viewport to the previous (`delta < 0`) or next (`delta > 0`) OSC 133 semantic prompt row.
    /// Returns `true` if the viewport scrolled.
    pub fn jump_to_prompt(&mut self, delta: isize) -> bool {
        self.jump_to_anchor(delta, &[])
    }

    /// Like [`Self::jump_to_prompt`], but the absolute screen rows in `extra` (sorted ascending,
    /// e.g. agent turn marks) are stops too.
    pub fn jump_to_anchor(&mut self, delta: isize, extra: &[u64]) -> bool {
        let Some(row) = self.jump_target(self.scrollbar().offset, delta, extra) else {
            return false;
        };
        self.scroll_to_row(row);
        true
    }

    /// Where a viewport whose top is the absolute screen row `from` lands when it jumps `delta`
    /// stops (OSC 133 prompts and the rows in `extra`, sorted ascending): up for `delta < 0`,
    /// down otherwise, and on to the bottom past the last stop. `None` when it would not move.
    /// Nothing scrolls.
    pub fn jump_target(&self, from: u64, delta: isize, extra: &[u64]) -> Option<u64> {
        self.jump_target_among(from, delta, |cur| self.anchor_from(cur, delta, extra))
    }

    /// Like [`Self::jump_target`], with `find` giving the stop `delta` away from a row.
    pub fn jump_target_among(
        &self,
        from: u64,
        delta: isize,
        find: impl FnOnce(u64) -> Option<u64>,
    ) -> Option<u64> {
        if delta == 0 {
            return None;
        }
        let sb = self.scrollbar();
        if sb.total == 0 {
            return None;
        }
        let max_offset = sb.total.saturating_sub(sb.len);
        let cur = from.min(max_offset);

        let target = find(cur);
        let target = if delta < 0 {
            target
        } else {
            // Past the last anchor, go on to the bottom.
            target
                .map(|y| y.min(max_offset))
                .or((cur < max_offset).then_some(max_offset))
        };
        target.filter(|row| *row != cur)
    }

    /// The `delta`-th OSC 133 prompt row (or row in `extra`, sorted ascending) above
    /// (`delta < 0`) or below `from`; with fewer than that, the furthest one. `None` without any.
    pub fn anchor_from(&self, from: u64, delta: isize, extra: &[u64]) -> Option<u64> {
        let is_anchor = |y: &u64| {
            extra.binary_search(y).is_ok()
                || self.row_semantic_prompt(*y) == ffi::GHOSTTY_ROW_SEMANTIC_PROMPT
        };
        let total = self.scrollbar().total;
        let count = delta.unsigned_abs();
        if delta < 0 {
            let above = (0..from.min(total)).rev();
            above.filter(is_anchor).take(count).last()
        } else {
            let below = from.saturating_add(1)..total;
            below.filter(is_anchor).take(count).last()
        }
    }

    /// Reference to the first cell of an absolute screen row. Finding a row walks the page list
    /// from the top, so readers look it up once and step through the cells by setting `x` (below
    /// the terminal's width). Valid until the terminal changes.
    fn row_grid_ref(&self, row: u64) -> Option<ffi::GhosttyGridRef> {
        let point = ffi::GhosttyPoint {
            tag: ffi::GHOSTTY_POINT_TAG_SCREEN,
            value: ffi::GhosttyPointValue {
                coordinate: ffi::GhosttyPointCoordinate {
                    x: 0,
                    y: u32::try_from(row).ok()?,
                },
            },
        };
        let mut gref = ffi::GhosttyGridRef::default();
        let res = unsafe { ffi::ghostty_terminal_grid_ref(self.raw, point, &mut gref) };
        (res == ffi::GHOSTTY_SUCCESS).then_some(gref)
    }

    /// Whether absolute screen `row` soft-wrapped: the line on it goes on in the next row.
    fn row_soft_wraps(&self, row: u64) -> bool {
        let Some(gref) = self.row_grid_ref(row) else {
            return false;
        };
        let mut raw_row: ffi::GhosttyRow = 0;
        if unsafe { ffi::ghostty_grid_ref_row(&gref, &mut raw_row) } != ffi::GHOSTTY_SUCCESS {
            return false;
        }
        let mut wraps = false;
        unsafe {
            ffi::ghostty_row_get(
                raw_row,
                ffi::GHOSTTY_ROW_DATA_WRAP,
                (&mut wraps as *mut bool).cast(),
            );
        }
        wraps
    }

    fn row_semantic_prompt(&self, row: u64) -> c_int {
        self.row_grid_ref(row)
            .map_or(ffi::GHOSTTY_ROW_SEMANTIC_NONE, |gref| {
                Self::semantic_prompt(&gref)
            })
    }

    fn semantic_prompt(gref: &ffi::GhosttyGridRef) -> c_int {
        let mut raw_row: ffi::GhosttyRow = 0;
        if unsafe { ffi::ghostty_grid_ref_row(gref, &mut raw_row) } != ffi::GHOSTTY_SUCCESS {
            return ffi::GHOSTTY_ROW_SEMANTIC_NONE;
        }
        let mut sem: c_int = ffi::GHOSTTY_ROW_SEMANTIC_NONE;
        unsafe {
            ffi::ghostty_row_get(
                raw_row,
                ffi::GHOSTTY_ROW_DATA_SEMANTIC_PROMPT,
                (&mut sem as *mut c_int).cast(),
            );
        }
        sem
    }

    /// Classify a single absolute screen row using OSC 133 row & cell semantic metadata.
    ///
    /// Returns `(is_prompt_or_input_only, has_nonblank_output)`.
    fn classify_semantic_row(&self, row: u64) -> (bool, bool) {
        let row_sem = self.row_semantic_prompt(row);
        if row_sem == ffi::GHOSTTY_ROW_SEMANTIC_PROMPT
            || row_sem == ffi::GHOSTTY_ROW_SEMANTIC_PROMPT_CONTINUATION
        {
            return (true, false);
        }
        let Some(mut gref) = self.row_grid_ref(row) else {
            return (false, false);
        };
        let cols = self.callbacks_ref().cols;
        let keys = [
            ffi::GHOSTTY_CELL_DATA_CONTENT_TAG,
            ffi::GHOSTTY_CELL_DATA_CODEPOINT,
            ffi::GHOSTTY_CELL_DATA_SEMANTIC_CONTENT,
        ];
        let mut has_input_or_prompt = false;
        let mut has_output_text = false;
        for x in 0..cols {
            gref.x = x;
            let mut raw_cell: ffi::GhosttyCell = 0;
            if unsafe { ffi::ghostty_grid_ref_cell(&gref, &mut raw_cell) } != ffi::GHOSTTY_SUCCESS {
                continue;
            }
            let mut content_tag: c_int = ffi::GHOSTTY_CELL_CONTENT_CODEPOINT;
            let mut codepoint: u32 = 0;
            let mut cell_sem: c_int = ffi::GHOSTTY_CELL_SEMANTIC_OUTPUT;
            let mut vals: [*mut c_void; 3] = [
                (&mut content_tag as *mut c_int).cast(),
                (&mut codepoint as *mut u32).cast(),
                (&mut cell_sem as *mut c_int).cast(),
            ];
            let mut written: usize = 0;
            unsafe {
                ffi::ghostty_cell_get_multi(
                    raw_cell,
                    keys.len(),
                    keys.as_ptr(),
                    vals.as_mut_ptr(),
                    &mut written,
                );
            }
            let has_visible_text = match content_tag {
                ffi::GHOSTTY_CELL_CONTENT_CODEPOINT => codepoint != 0 && codepoint != b' ' as u32,
                ffi::GHOSTTY_CELL_CONTENT_CODEPOINT_GRAPHEME => true,
                _ => false,
            };
            if !has_visible_text {
                continue;
            }
            match cell_sem {
                ffi::GHOSTTY_CELL_SEMANTIC_INPUT | ffi::GHOSTTY_CELL_SEMANTIC_PROMPT => {
                    has_input_or_prompt = true;
                }
                _ => {
                    has_output_text = true;
                }
            }
        }
        if has_input_or_prompt && !has_output_text {
            (true, false)
        } else {
            (false, has_output_text)
        }
    }

    fn output_span_in_prompt_block(&self, prompt_start: u64, block_end: u64) -> Option<(u64, u64)> {
        let mut r = prompt_start;
        while r < block_end {
            let (is_header, _) = self.classify_semantic_row(r);
            if !is_header {
                break;
            }
            r += 1;
        }
        // Only the ends are classified: reading every cell of a long output is slow.
        let is_output = |&row: &u64| {
            let (is_header, has_output) = self.classify_semantic_row(row);
            !is_header && has_output
        };
        let first_out = (r..block_end).find(is_output)?;
        let last_out = (first_out..block_end).rev().find(is_output)?;
        Some((first_out, last_out))
    }

    /// The commands on screen and in scrollback that printed something, newest first, at most
    /// `max` of them (OSC 133). A command still running counts once it has output.
    pub fn command_outputs(&self, max: usize) -> Vec<CommandOutput> {
        let mut found = Vec::new();
        let mut block_end = self.scrollbar().total;
        while found.len() < max && block_end > 0 {
            let Some(prompt_row) = self.prev_prompt_row(block_end - 1) else {
                break;
            };
            found.extend(self.command_output_in_block(prompt_row, block_end));
            block_end = prompt_row;
        }
        found
    }

    /// The command whose OSC 133 prompt starts on `prompt_row`, if it printed something.
    pub fn command_output_at_prompt(&self, prompt_row: u64) -> Option<CommandOutput> {
        if self.row_semantic_prompt(prompt_row) != ffi::GHOSTTY_ROW_SEMANTIC_PROMPT {
            return None;
        }
        let block_end = self.next_prompt_row(prompt_row, self.scrollbar().total);
        self.command_output_in_block(prompt_row, block_end)
    }

    fn command_output_in_block(&self, prompt_row: u64, block_end: u64) -> Option<CommandOutput> {
        let (start_row, end_row) = self.output_span_in_prompt_block(prompt_row, block_end)?;
        Some(CommandOutput {
            prompt_row,
            start_row,
            end_row,
            command: self.command_line_text(prompt_row, start_row),
            last_line: one_line(&self.screen_row_text(end_row)),
        })
    }

    /// What was typed at the prompt in `prompt_row..output_row`, on one line. A shell that does
    /// not mark its input (no `OSC 133;B`) gives the prompt's last line instead.
    fn command_line_text(&self, prompt_row: u64, output_row: u64) -> String {
        const MAX_ROWS: u64 = 32;
        let rows = prompt_row..output_row.min(prompt_row + MAX_ROWS);
        let mut typed = String::new();
        for row in rows.clone() {
            let cells = self.read_screen_row_cells(row).unwrap_or_default();
            let Some(mut gref) = self.row_grid_ref(row) else {
                break;
            };
            let mut wrapped = false;
            for (x, (text, width)) in (0u16..).zip(&cells) {
                if matches!(width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
                    continue;
                }
                gref.x = x;
                let is_input = cell_semantic_content(&gref) == ffi::GHOSTTY_CELL_SEMANTIC_INPUT;
                let text = text.as_str();
                wrapped = is_input && !text.is_empty();
                if is_input {
                    typed.push_str(if text.is_empty() { " " } else { text });
                }
            }
            // A row filled to its last column goes on in the next one.
            if !wrapped {
                typed.push(' ');
            }
        }
        let typed = one_line(&typed);
        if !typed.is_empty() {
            return typed;
        }
        rows.rev()
            .map(|row| one_line(&self.screen_row_text(row)))
            .find(|line| !line.is_empty())
            .unwrap_or_default()
    }

    fn screen_row_text(&self, row: u64) -> String {
        self.extract_screen_range(row, 0, row, u16::MAX, ExtractMode::Line)
    }

    /// Absolute screen row of the nearest OSC 133 prompt at or above `row`.
    pub fn prompt_row_at_or_above(&self, row: u64) -> Option<u64> {
        self.prompt_row_in_range(0, row)
    }

    /// Absolute screen row of the nearest OSC 133 prompt in `min_inclusive..=max_inclusive`.
    pub fn prompt_row_in_range(&self, min_inclusive: u64, max_inclusive: u64) -> Option<u64> {
        let sb = self.scrollbar();
        if sb.total == 0 {
            return None;
        }
        let hi = max_inclusive.min(sb.total - 1);
        if min_inclusive > hi {
            return None;
        }
        self.prev_prompt_row_bounded(hi, min_inclusive)
    }

    fn prev_prompt_row(&self, from_inclusive: u64) -> Option<u64> {
        self.prev_prompt_row_bounded(from_inclusive, 0)
    }

    fn prev_prompt_row_bounded(&self, from_inclusive: u64, min_inclusive: u64) -> Option<u64> {
        let mut y = from_inclusive;
        loop {
            if self.row_semantic_prompt(y) == ffi::GHOSTTY_ROW_SEMANTIC_PROMPT {
                return Some(y);
            }
            if y <= min_inclusive {
                return None;
            }
            y -= 1;
        }
    }

    fn next_prompt_row(&self, after_exclusive: u64, total: u64) -> u64 {
        for y in (after_exclusive + 1)..total {
            if self.row_semantic_prompt(y) == ffi::GHOSTTY_ROW_SEMANTIC_PROMPT {
                return y;
            }
        }
        total
    }

    /// Locate the inclusive absolute row range `(start_row, end_row)` of an OSC 133 command's
    /// output block.
    ///
    /// - `at_row == None`: finds the most recent non-empty command output (skipping a trailing
    ///   idle prompt with no output below it).
    /// - `at_row == Some(row)`: finds the command output for the prompt block enclosing `row`;
    ///   if that prompt has no output yet (e.g. cursor is on the current idle prompt), falls
    ///   back to the preceding command's output.
    pub fn command_output_range(&self, at_row: Option<u64>) -> Option<(u64, u64)> {
        let sb = self.scrollbar();
        if sb.total == 0 {
            return None;
        }
        let mut block_end = sb.total;
        let mut search_from = match at_row {
            Some(row) => {
                let clamped = row.min(sb.total - 1);
                let p = self.prev_prompt_row(clamped)?;
                let next_p = self.next_prompt_row(p, sb.total);
                if let Some(span) = self.output_span_in_prompt_block(p, next_p) {
                    return Some(span);
                }
                if p == 0 {
                    return None;
                }
                block_end = p;
                p - 1
            }
            None => sb.total - 1,
        };

        loop {
            let p = self.prev_prompt_row(search_from)?;
            if let Some(span) = self.output_span_in_prompt_block(p, block_end) {
                return Some(span);
            }
            if p == 0 {
                return None;
            }
            block_end = p;
            search_from = p - 1;
        }
    }

    /// Extract the plain-text output and inclusive absolute row range `(start_row, end_row, text)`
    /// of an OSC 133 command output block (see [`Self::command_output_range`]).
    pub fn extract_command_output(&self, at_row: Option<u64>) -> Option<(u64, u64, String)> {
        let (sr, er) = self.command_output_range(at_row)?;
        let max_col = self.callbacks_ref().cols.saturating_sub(1);
        let text = self.extract_screen_range(sr, 0, er, max_col, ExtractMode::Line);
        Some((sr, er, text))
    }

    pub fn take_title_if_changed(&mut self) -> Option<String> {
        if !self.callbacks_ref().title_dirty {
            return None;
        }
        self.callbacks_mut().title_dirty = false;
        let mut title = ffi::GhosttyString::default();
        let res = unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_TITLE,
                (&mut title as *mut ffi::GhosttyString).cast(),
            )
        };
        if res == ffi::GHOSTTY_SUCCESS && !title.ptr.is_null() && title.len > 0 {
            let bytes = unsafe { std::slice::from_raw_parts(title.ptr, title.len) };
            Some(String::from_utf8_lossy(bytes).into_owned())
        } else {
            Some(String::new())
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16, cell_width_px: u32, cell_height_px: u32) {
        self.searched = None;
        let cols = cols.max(1);
        let rows = rows.max(1);
        let res = unsafe {
            ffi::ghostty_terminal_resize(self.raw, cols, rows, cell_width_px, cell_height_px)
        };
        if res == ffi::GHOSTTY_SUCCESS {
            let cb = self.callbacks_mut();
            cb.cols = cols;
            cb.rows = rows;
            cb.cell_width_px = cell_width_px;
            cb.cell_height_px = cell_height_px;
        }
    }

    pub fn scroll_delta(&mut self, delta: isize) {
        let behavior = ffi::GhosttyTerminalScrollViewport {
            tag: ffi::GHOSTTY_SCROLL_VIEWPORT_DELTA,
            value: ffi::GhosttyTerminalScrollViewportValue { delta },
        };
        unsafe {
            ffi::ghostty_terminal_scroll_viewport(self.raw, behavior);
        }
    }

    pub fn scroll_top(&mut self) {
        let behavior = ffi::GhosttyTerminalScrollViewport {
            tag: ffi::GHOSTTY_SCROLL_VIEWPORT_TOP,
            value: ffi::GhosttyTerminalScrollViewportValue { _padding: [0; 2] },
        };
        unsafe {
            ffi::ghostty_terminal_scroll_viewport(self.raw, behavior);
        }
    }

    pub fn scroll_bottom(&mut self) {
        let behavior = ffi::GhosttyTerminalScrollViewport {
            tag: ffi::GHOSTTY_SCROLL_VIEWPORT_BOTTOM,
            value: ffi::GhosttyTerminalScrollViewportValue { _padding: [0; 2] },
        };
        unsafe {
            ffi::ghostty_terminal_scroll_viewport(self.raw, behavior);
        }
    }

    pub fn scroll_to_row(&mut self, row: u64) {
        let behavior = ffi::GhosttyTerminalScrollViewport {
            tag: ffi::GHOSTTY_SCROLL_VIEWPORT_ROW,
            value: ffi::GhosttyTerminalScrollViewportValue { row: row as usize },
        };
        unsafe {
            ffi::ghostty_terminal_scroll_viewport(self.raw, behavior);
        }
    }

    /// Run `f` with the viewport's top at the absolute screen row `top`, then put the viewport
    /// back on the active area. For reading a part of the screen that is not the one being
    /// followed, e.g. one client's scrolled view.
    ///
    /// Moving the viewport loses track of which rows changed since the last snapshot, so the
    /// next [`Self::snapshot_dirty`] of the active area must be called with `force_full`.
    pub fn with_viewport_at<R>(&mut self, top: u64, f: impl FnOnce(&mut Self) -> R) -> R {
        struct RestoreBottom<'a>(&'a mut Terminal);
        impl Drop for RestoreBottom<'_> {
            fn drop(&mut self) {
                self.0.scroll_bottom();
            }
        }
        self.scroll_to_row(top);
        let guard = RestoreBottom(self);
        f(guard.0)
    }

    /// Query the current scrollbar geometry (total rows, viewport top offset, viewport height).
    pub fn scrollbar(&self) -> Scrollbar {
        let mut sb = ffi::GhosttyTerminalScrollbar::default();
        let res = unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                (&mut sb as *mut ffi::GhosttyTerminalScrollbar).cast(),
            )
        };
        if res == ffi::GHOSTTY_SUCCESS {
            Scrollbar {
                total: sb.total,
                offset: sb.offset,
                len: sb.len,
            }
        } else {
            let rows = u64::from(self.callbacks_ref().rows);
            Scrollbar {
                total: rows,
                offset: 0,
                len: rows,
            }
        }
    }

    /// The rows of the screen (scrollback and active area) from `first` down as plain UTF-8 text,
    /// one physical terminal row per `\n`-separated line. Blank rows at the end may be left out.
    fn format_rows_from(&self, first: u64) -> Option<String> {
        let sb = self.scrollbar();
        let cols = self.callbacks_ref().cols;
        let selection = if first == 0 {
            None
        } else {
            let start = self.row_grid_ref(first)?;
            let mut end = self.row_grid_ref(sb.total.checked_sub(1)?)?;
            end.x = cols - 1;
            Some(ffi::GhosttySelection {
                size: std::mem::size_of::<ffi::GhosttySelection>(),
                start,
                end,
                rectangle: false,
            })
        };
        let opts = ffi::GhosttyFormatterTerminalOptions {
            size: std::mem::size_of::<ffi::GhosttyFormatterTerminalOptions>(),
            emit: ffi::GHOSTTY_FORMATTER_FORMAT_PLAIN,
            unwrap: false,
            trim: true,
            extra: ffi::GhosttyFormatterTerminalExtra::default(),
            selection: selection.as_ref().map_or(ptr::null(), ptr::from_ref),
        };
        let mut fmt: ffi::GhosttyFormatter = ptr::null_mut();
        let res =
            unsafe { ffi::ghostty_formatter_terminal_new(ptr::null(), &mut fmt, self.raw, opts) };
        if res != ffi::GHOSTTY_SUCCESS || fmt.is_null() {
            return None;
        }
        // Formatting is what takes the time, and asking for the size formats too. ASCII text fits
        // in this, and what is not written to is only address space.
        let rows = sb.total.saturating_sub(first);
        let mut size = usize::try_from(rows)
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::from(cols) + 1);
        let mut buf: Vec<u8> = Vec::new();
        let formatted = loop {
            if buf.try_reserve_exact(size).is_err() {
                break false;
            }
            let mut written: usize = 0;
            let res = unsafe {
                ffi::ghostty_formatter_format_buf(
                    fmt,
                    buf.as_mut_ptr(),
                    buf.capacity(),
                    &mut written,
                )
            };
            if res == ffi::GHOSTTY_SUCCESS && written <= buf.capacity() {
                // SAFETY: the library wrote that many bytes.
                unsafe { buf.set_len(written) };
                break true;
            }
            if res != ffi::GHOSTTY_OUT_OF_SPACE || written <= buf.capacity() {
                break false;
            }
            size = written;
        };
        unsafe {
            ffi::ghostty_formatter_free(fmt);
        }
        formatted.then(|| {
            String::from_utf8(buf)
                .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
        })
    }

    /// Read plain-text cell contents and widths for a single absolute screen row `y`.
    fn read_screen_row_cells(&self, row: u64) -> Option<Vec<(CellText, CellWidth)>> {
        let mut gref = self.row_grid_ref(row)?;
        let cols = self.callbacks_ref().cols;
        let mut out = Vec::with_capacity(cols as usize);
        let mut cp_buf = [0u32; 16];

        for x in 0..cols {
            gref.x = x;
            let mut raw_cell: ffi::GhosttyCell = 0;
            if unsafe { ffi::ghostty_grid_ref_cell(&gref, &mut raw_cell) } != ffi::GHOSTTY_SUCCESS {
                out.push((CellText::empty(), CellWidth::Narrow));
                continue;
            }
            let mut content_tag: c_int = ffi::GHOSTTY_CELL_CONTENT_CODEPOINT;
            let mut wide_raw: c_int = ffi::GHOSTTY_CELL_WIDE_NARROW;
            let mut codepoint: u32 = 0;
            let keys = [
                ffi::GHOSTTY_CELL_DATA_CONTENT_TAG,
                ffi::GHOSTTY_CELL_DATA_WIDE,
                ffi::GHOSTTY_CELL_DATA_CODEPOINT,
            ];
            let mut vals: [*mut c_void; 3] = [
                (&mut content_tag as *mut c_int).cast(),
                (&mut wide_raw as *mut c_int).cast(),
                (&mut codepoint as *mut u32).cast(),
            ];
            let mut written: usize = 0;
            unsafe {
                ffi::ghostty_cell_get_multi(
                    raw_cell,
                    keys.len(),
                    keys.as_ptr(),
                    vals.as_mut_ptr(),
                    &mut written,
                );
            }
            let width = match wide_raw {
                ffi::GHOSTTY_CELL_WIDE_WIDE => CellWidth::Wide,
                ffi::GHOSTTY_CELL_WIDE_SPACER_TAIL => CellWidth::SpacerTail,
                ffi::GHOSTTY_CELL_WIDE_SPACER_HEAD => CellWidth::SpacerHead,
                _ => CellWidth::Narrow,
            };
            let text = match content_tag {
                ffi::GHOSTTY_CELL_CONTENT_CODEPOINT => {
                    if codepoint == 0 {
                        CellText::empty()
                    } else if let Some(ch) = char::from_u32(codepoint) {
                        CellText::from_char(ch)
                    } else {
                        CellText::empty()
                    }
                }
                ffi::GHOSTTY_CELL_CONTENT_CODEPOINT_GRAPHEME => {
                    let mut len: usize = 0;
                    let gres = unsafe {
                        ffi::ghostty_grid_ref_graphemes(
                            &gref,
                            cp_buf.as_mut_ptr(),
                            cp_buf.len(),
                            &mut len,
                        )
                    };
                    if gres == ffi::GHOSTTY_SUCCESS && len > 0 {
                        let mut s = String::new();
                        for &cp in &cp_buf[..len.min(cp_buf.len())] {
                            if let Some(ch) = char::from_u32(cp) {
                                s.push(ch);
                            }
                        }
                        CellText::from(s)
                    } else if gres == ffi::GHOSTTY_OUT_OF_SPACE && len > 0 {
                        let mut dyn_cp = vec![0u32; len];
                        let mut len2: usize = 0;
                        let gres2 = unsafe {
                            ffi::ghostty_grid_ref_graphemes(
                                &gref,
                                dyn_cp.as_mut_ptr(),
                                dyn_cp.len(),
                                &mut len2,
                            )
                        };
                        if gres2 == ffi::GHOSTTY_SUCCESS && len2 > 0 {
                            let mut s = String::new();
                            for &cp in &dyn_cp[..len2.min(dyn_cp.len())] {
                                if let Some(ch) = char::from_u32(cp) {
                                    s.push(ch);
                                }
                            }
                            CellText::from(s)
                        } else {
                            CellText::empty()
                        }
                    } else {
                        CellText::empty()
                    }
                }
                _ => CellText::empty(),
            };
            out.push((text, width));
        }
        Some(out)
    }

    /// Search the entire screen (scrollback + active viewport) for `query`.
    ///
    /// When `case_sensitive` is `None`, smart-case is used (case-insensitive if `query`
    /// contains no uppercase characters, case-sensitive otherwise).
    /// Returns `(matches, truncated)` ordered top-to-bottom, left-to-right.
    pub fn search_scrollback(
        &mut self,
        query: &str,
        case_sensitive: Option<bool>,
        around: (u64, u16),
        max_matches: usize,
    ) -> (Vec<SearchMatch>, bool) {
        if query.is_empty() || max_matches == 0 {
            return (Vec::new(), false);
        }
        let sensitive = case_sensitive.unwrap_or_else(|| query.chars().any(char::is_uppercase));
        let needle = if sensitive {
            query.to_string()
        } else {
            query.to_lowercase()
        };
        if needle.is_empty() {
            return (Vec::new(), false);
        }

        let Some(text) = self.searched.take().or_else(|| self.format_rows_from(0)) else {
            return (Vec::new(), false);
        };
        let found = self.search_text(&text, &needle, sensitive, around, max_matches);
        self.searched = Some(text);
        found
    }

    /// The search is over: let go of the text it read.
    pub fn forget_search(&mut self) {
        self.searched = None;
    }

    fn search_text(
        &self,
        formatted: &str,
        needle: &str,
        sensitive: bool,
        around: (u64, u16),
        max_matches: usize,
    ) -> (Vec<SearchMatch>, bool) {
        let mut found = MatchesAround::new(around, max_matches);
        let cols = usize::from(self.callbacks_ref().cols);
        // How many columns the text of a row can lack at its end with a match going on below it:
        // `formatted` has no spaces there, and a wide character may not have fit.
        let lacking = needle.matches(' ').count() + usize::from(!needle.is_ascii());
        // Where the search goes on after a match that ended in a later row.
        let mut resume = (0u64, 0u16);
        let mut lines = formatted.split('\n');
        let mut next_row = 0u64;

        while let Some(line) = lines.next() {
            let row = next_row;
            next_row += 1;
            if row < resume.0 {
                continue;
            }
            // The first column after the last match.
            let mut free = if row == resume.0 { resume.1 } else { 0 };

            if line.is_ascii() && needle.is_ascii() {
                // Fast ASCII path: byte offset == 0-based grid column.
                let hay = line.as_bytes();
                let ndl = needle.as_bytes();
                let mut pos = usize::from(free);
                while pos + ndl.len() <= hay.len() {
                    let matched = if sensitive {
                        &hay[pos..pos + ndl.len()] == ndl
                    } else {
                        hay[pos..pos + ndl.len()]
                            .iter()
                            .zip(ndl.iter())
                            .all(|(a, b)| a.to_ascii_lowercase() == *b)
                    };
                    if matched {
                        let start_col = pos as u16;
                        pos += ndl.len();
                        free = pos as u16;
                        if !found.push(SearchMatch {
                            row,
                            start_col,
                            end_col: free - 1,
                        }) {
                            return found.finish();
                        }
                    } else {
                        pos += 1;
                    }
                }
            } else {
                // Quick pre-check before touching grid_ref for non-ASCII rows.
                let row_hay = if sensitive {
                    std::borrow::Cow::Borrowed(line)
                } else {
                    std::borrow::Cow::Owned(line.to_lowercase())
                };
                if row_hay.contains(needle)
                    && let Some(text) = self.row_text(row, sensitive)
                {
                    let mut from = text.start_cols.partition_point(|col| *col < free);
                    while let Some(rel) = text.text[from..].find(needle) {
                        let start = from + rel;
                        from = start + needle.len();
                        let end_col = text.end_cols[from - 1];
                        free = end_col.saturating_add(1);
                        if !found.push(SearchMatch {
                            row,
                            start_col: text.start_cols[start],
                            end_col,
                        }) {
                            return found.finish();
                        }
                    }
                }
            }

            if line.is_ascii() && line.len() + lacking < cols {
                continue;
            }
            if let Some(next) = lines.clone().next()
                && let Some((m, end)) =
                    self.match_over_wrap((row, line), next, free, needle, sensitive)
            {
                if !found.push(m) {
                    return found.finish();
                }
                resume = end;
            }
        }

        found.finish()
    }

    /// The match that starts in `row` at `free` or after it and ends in a row the text wrapped to,
    /// `next` being the one below: its part in `row`, and the position after its end.
    fn match_over_wrap(
        &self,
        (row, line): (u64, &str),
        next: &str,
        free: u16,
        needle: &str,
        sensitive: bool,
    ) -> Option<(SearchMatch, (u64, u16))> {
        let lower = |c: char| {
            let folded = (!sensitive).then(|| c.to_lowercase());
            let as_is = sensitive.then_some(c);
            folded.into_iter().flatten().chain(as_is)
        };
        let ascii = line.is_ascii() && needle.is_ascii();
        let mut start: Option<RowText> = None;
        for at in (1..needle.len())
            .rev()
            .filter(|at| needle.is_char_boundary(*at))
        {
            let (head, tail) = needle.split_at(at);
            // The rows as formatted say no to nearly everything.
            let shown = head.trim_end();
            let ends = if ascii {
                let from = line.len().checked_sub(shown.len());
                from.is_some_and(|from| line[from..].eq_ignore_ascii_case(shown))
            } else {
                let mut line = line.chars().flat_map(lower).rev();
                shown.chars().rev().all(|c| line.next() == Some(c))
            };
            let begins = || {
                let next = next.chars().flat_map(lower);
                next.zip(tail.chars()).all(|(a, b)| a == b)
            };
            if !ends || !begins() {
                continue;
            }
            if start.is_none() {
                start = Some(self.row_text(row, sensitive)?);
            }
            let first = start.as_ref()?;
            if !first.text.ends_with(head) {
                continue;
            }
            let start_col = first.start_cols[first.text.len() - head.len()];
            if start_col < free {
                continue;
            }
            if let Some(end) = self.wrapped_text_goes_on(row, tail, sensitive) {
                let end_col = first.end_cols.last().copied()?;
                let m = SearchMatch {
                    row,
                    start_col,
                    end_col,
                };
                return Some((m, end));
            }
        }
        None
    }

    /// Where `rest` ends, if the text of `row` wraps and goes on with it below.
    fn wrapped_text_goes_on(
        &self,
        mut row: u64,
        mut rest: &str,
        sensitive: bool,
    ) -> Option<(u64, u16)> {
        loop {
            if !self.row_soft_wraps(row) {
                return None;
            }
            row += 1;
            let below = self.row_text(row, sensitive)?;
            if below.text.starts_with(rest) {
                let end_col = below.end_cols[rest.len() - 1];
                return Some((row, end_col.saturating_add(1)));
            }
            if below.text.is_empty() {
                return None;
            }
            rest = rest.strip_prefix(below.text.as_str())?;
        }
    }

    /// The text of `row` for a search, blank cells as spaces.
    fn row_text(&self, row: u64, sensitive: bool) -> Option<RowText> {
        let cells = self.read_screen_row_cells(row)?;
        let mut out = RowText::default();
        for (c, (cell_text, width)) in cells.iter().enumerate() {
            if matches!(width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
                continue;
            }
            let col = c as u16;
            let end_col = col.saturating_add(u16::from(*width == CellWidth::Wide));
            let piece = if cell_text.is_empty() {
                " "
            } else {
                cell_text.as_str()
            };
            if sensitive {
                out.text.push_str(piece);
            } else {
                out.text.push_str(&piece.to_lowercase());
            }
            out.start_cols.resize(out.text.len(), col);
            out.end_cols.resize(out.text.len(), end_col);
        }
        Some(out)
    }

    /// Extract plain UTF-8 text from an arbitrary absolute screen-coordinate range
    /// (spanning scrollback and/or active viewport).
    pub fn extract_screen_range(
        &self,
        start_row: u64,
        start_col: u16,
        end_row: u64,
        end_col: u16,
        mode: ExtractMode,
    ) -> String {
        let sb = self.scrollbar();
        let cols = self.callbacks_ref().cols;
        if sb.total == 0 || cols == 0 {
            return String::new();
        }
        let max_row = sb.total - 1;
        let max_col = cols - 1;

        let a = (start_row.min(max_row), start_col.min(max_col));
        let b = (end_row.min(max_row), end_col.min(max_col));
        let ((sr, sc), (er, ec)) = if a <= b { (a, b) } else { (b, a) };

        let mut out = String::new();
        let (block_c0, block_c1) = if sc <= ec { (sc, ec) } else { (ec, sc) };

        for row in sr..=er {
            let Some(cells) = self.read_screen_row_cells(row) else {
                if row < er {
                    out.push('\n');
                }
                continue;
            };
            let (c0, c1) = match mode {
                ExtractMode::Line => (0, max_col),
                ExtractMode::Block => (block_c0, block_c1),
                ExtractMode::Char => {
                    let left = if row == sr { sc } else { 0 };
                    let right = if row == er { ec } else { max_col };
                    (left, right)
                }
            };
            let mut line = String::new();
            for col in c0..=c1 {
                if let Some((text, width)) = cells.get(col as usize) {
                    if matches!(width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
                        continue;
                    }
                    if text.is_empty() {
                        line.push(' ');
                    } else {
                        line.push_str(text.as_str());
                    }
                }
            }
            // A row that soft-wrapped goes on in the next one: no line ends here, and the
            // blanks at its end are part of the line. A block is cut out of the grid as it is.
            if row < er && mode != ExtractMode::Block && self.row_soft_wraps(row) {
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

    pub fn kitty_keyboard_flags(&self) -> u8 {
        let mut flags: u8 = 0;
        unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS,
                (&mut flags as *mut u8).cast(),
            );
        }
        flags
    }

    pub fn focus_reporting_enabled(&self) -> bool {
        self.mode_enabled(ffi::GHOSTTY_MODE_FOCUS_EVENT)
    }

    pub fn bracketed_paste_enabled(&self) -> bool {
        self.mode_enabled(ffi::GHOSTTY_MODE_BRACKETED_PASTE)
    }

    fn mode_enabled(&self, mode: ffi::GhosttyMode) -> bool {
        let mut cfg = ffi::GhosttyTerminalModeConfig { mode, value: false };
        let res = unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_MODE,
                (&mut cfg as *mut ffi::GhosttyTerminalModeConfig).cast(),
            )
        };
        res == ffi::GHOSTTY_SUCCESS && cfg.value
    }

    fn populate_key_event(&mut self, input: &KeyInput<'_>) {
        let action = match input.action {
            KeyAction::Release => ffi::GHOSTTY_KEY_ACTION_RELEASE,
            KeyAction::Press => ffi::GHOSTTY_KEY_ACTION_PRESS,
            KeyAction::Repeat => ffi::GHOSTTY_KEY_ACTION_REPEAT,
        };
        unsafe {
            ffi::ghostty_key_encoder_setopt_from_terminal(self.key_encoder, self.raw);
            // On macOS the library takes Alt for an Option key that composed the text, and drops
            // it, unless told otherwise. A window sends Alt only when it is meant as Alt.
            let option_as_alt = ffi::GHOSTTY_OPTION_AS_ALT_TRUE;
            ffi::ghostty_key_encoder_setopt(
                self.key_encoder,
                ffi::GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                (&raw const option_as_alt).cast(),
            );
            ffi::ghostty_key_event_set_action(self.key_event, action);
            ffi::ghostty_key_event_set_key(self.key_event, input.key as c_int);
            ffi::ghostty_key_event_set_mods(self.key_event, input.mods.0);
            ffi::ghostty_key_event_set_consumed_mods(self.key_event, input.consumed_mods.0);
            ffi::ghostty_key_event_set_composing(self.key_event, input.composing);
            ffi::ghostty_key_event_set_unshifted_codepoint(
                self.key_event,
                input.unshifted_codepoint,
            );
            match input.utf8 {
                Some(s) if !s.is_empty() => ffi::ghostty_key_event_set_utf8(
                    self.key_event,
                    s.as_ptr() as *const c_char,
                    s.len(),
                ),
                _ => ffi::ghostty_key_event_set_utf8(self.key_event, ptr::null(), 0),
            }
        }
    }

    pub fn encode_key(&mut self, input: &KeyInput<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_key_into(input, &mut out);
        out
    }

    /// Zero-allocation variant of [`Self::encode_key`] writing into a caller-supplied buffer.
    /// Falls back to `out.resize(...)` only if the encoded sequence exceeds `out.capacity()`.
    pub fn encode_key_into(&mut self, input: &KeyInput<'_>, out: &mut Vec<u8>) {
        self.encode_key_by_library(input, out);
        // `libghostty-vt` tells Ctrl+I from Tab, Ctrl+M from Enter and Ctrl+[ from Escape for
        // programs that did not ask it to, and sends nothing for them without text. Those
        // programs know only the control characters.
        if input.mods.contains(Mods::CTRL)
            && let Some((character, control)) = ambiguous_control(input)
            && self.kitty_keyboard_flags() == 0
        {
            let alt = input.mods.contains(Mods::ALT);
            let modifiers = if alt { 7 } else { 5 };
            // It gives the character as typed, so Caps Lock shows in it.
            let is_fixterms = |out: &[u8]| {
                [character, character.to_ascii_uppercase()]
                    .iter()
                    .any(|&c| out == format!("\x1b[{};{modifiers}u", c as u32).as_bytes())
            };
            let silent = input.action != KeyAction::Release && !input.composing;
            if is_fixterms(out) || (out.is_empty() && silent) {
                out.clear();
                out.extend(alt.then_some(0x1b));
                out.push(control);
            }
        }
    }

    fn encode_key_by_library(&mut self, input: &KeyInput<'_>, out: &mut Vec<u8>) {
        out.clear();
        self.populate_key_event(input);
        unsafe {
            let mut buf = [0u8; 128];
            let mut written: usize = 0;
            let res = ffi::ghostty_key_encoder_encode(
                self.key_encoder,
                self.key_event,
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
                &mut written,
            );
            if res == ffi::GHOSTTY_SUCCESS {
                out.extend_from_slice(&buf[..written.min(buf.len())]);
            } else if res == ffi::GHOSTTY_OUT_OF_SPACE && written > 0 {
                out.resize(written, 0);
                let res2 = ffi::ghostty_key_encoder_encode(
                    self.key_encoder,
                    self.key_event,
                    out.as_mut_ptr() as *mut c_char,
                    out.len(),
                    &mut written,
                );
                if res2 == ffi::GHOSTTY_SUCCESS {
                    out.truncate(written);
                } else {
                    out.clear();
                }
            }
        }
    }

    pub fn encode_focus(&self, focused: bool) -> Option<Vec<u8>> {
        if !self.focus_reporting_enabled() {
            return None;
        }
        let event = if focused {
            ffi::GHOSTTY_FOCUS_GAINED
        } else {
            ffi::GHOSTTY_FOCUS_LOST
        };
        let mut buf = [0u8; 16];
        let mut written: usize = 0;
        let res = unsafe {
            ffi::ghostty_focus_encode(
                event,
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
                &mut written,
            )
        };
        if res == ffi::GHOSTTY_SUCCESS && written > 0 {
            Some(buf[..written].to_vec())
        } else {
            None
        }
    }

    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        let mut input = text.as_bytes().to_vec();
        let bracketed = self.bracketed_paste_enabled();
        let mut out = vec![0u8; input.len() + 32];
        let mut written: usize = 0;
        let res = unsafe {
            ffi::ghostty_paste_encode(
                input.as_mut_ptr() as *mut c_char,
                input.len(),
                bracketed,
                out.as_mut_ptr() as *mut c_char,
                out.len(),
                &mut written,
            )
        };
        if res == ffi::GHOSTTY_SUCCESS {
            out.truncate(written);
            out
        } else if res == ffi::GHOSTTY_OUT_OF_SPACE && written > 0 {
            let mut input2 = text.as_bytes().to_vec();
            let mut out2 = vec![0u8; written];
            let res2 = unsafe {
                ffi::ghostty_paste_encode(
                    input2.as_mut_ptr() as *mut c_char,
                    input2.len(),
                    bracketed,
                    out2.as_mut_ptr() as *mut c_char,
                    out2.len(),
                    &mut written,
                )
            };
            if res2 == ffi::GHOSTTY_SUCCESS {
                out2.truncate(written);
                out2
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    }

    /// Returns whether synchronized output mode (DEC mode 2026) is currently active.
    pub fn sync_output_enabled(&self) -> bool {
        self.mode_enabled(ffi::GHOSTTY_MODE_SYNC_OUTPUT)
    }

    /// Whether the wheel presses the arrow keys: a full-screen program without mouse tracking,
    /// unless it turned that off (DEC mode 1007).
    pub fn wheel_presses_arrows(&self) -> bool {
        self.is_alternate_screen()
            && !self.mouse_tracking_enabled()
            && self.mode_enabled(ffi::GHOSTTY_MODE_ALTERNATE_SCROLL)
    }

    /// Returns whether the application inside this terminal currently has any
    /// mouse tracking mode enabled (X10, Normal, Button, or Any).
    pub fn mouse_tracking_enabled(&self) -> bool {
        let mut enabled = false;
        let res = unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING,
                (&mut enabled as *mut bool).cast(),
            )
        };
        res == ffi::GHOSTTY_SUCCESS && enabled
    }

    /// Returns the working directory reported via OSC 7 / OSC 9 / OSC 1337, if set.
    /// Strips a leading `file://<host>` URI prefix and percent-decodes it when present. `None`
    /// when `<host>` is another machine.
    pub fn pwd(&self) -> Option<String> {
        parse_terminal_pwd(self.raw)
    }

    /// Encode a pane-local mouse event using `libghostty-vt`'s live mouse tracking
    /// mode & format (X10 / UTF-8 / SGR / URxvt / SGR-Pixels).
    pub fn encode_mouse(&mut self, input: &MouseInput) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_mouse_into(input, &mut out);
        out
    }

    /// Zero-allocation variant of [`Self::encode_mouse`] writing into a caller-supplied buffer.
    pub fn encode_mouse_into(&mut self, input: &MouseInput, out: &mut Vec<u8>) {
        out.clear();
        unsafe {
            ffi::ghostty_mouse_encoder_setopt_from_terminal(self.mouse_encoder, self.raw);

            let (cw, ch, cols, rows) = {
                let cb = self.callbacks_ref();
                (
                    cb.cell_width_px.max(1),
                    cb.cell_height_px.max(1),
                    cb.cols.max(1),
                    cb.rows.max(1),
                )
            };
            let size = ffi::GhosttyMouseEncoderSize {
                size: std::mem::size_of::<ffi::GhosttyMouseEncoderSize>(),
                screen_width: u32::from(cols).saturating_mul(cw),
                screen_height: u32::from(rows).saturating_mul(ch),
                cell_width: cw,
                cell_height: ch,
                padding_top: 0,
                padding_bottom: 0,
                padding_right: 0,
                padding_left: 0,
            };
            ffi::ghostty_mouse_encoder_setopt(
                self.mouse_encoder,
                ffi::GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                (&size as *const ffi::GhosttyMouseEncoderSize).cast(),
            );
            ffi::ghostty_mouse_encoder_setopt(
                self.mouse_encoder,
                ffi::GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                (&input.any_button_pressed as *const bool).cast(),
            );

            let action = match input.action {
                MouseAction::Press => ffi::GHOSTTY_MOUSE_ACTION_PRESS,
                MouseAction::Release => ffi::GHOSTTY_MOUSE_ACTION_RELEASE,
                MouseAction::Motion => ffi::GHOSTTY_MOUSE_ACTION_MOTION,
            };
            ffi::ghostty_mouse_event_set_action(self.mouse_event, action);

            match input.button {
                Some(btn) => {
                    let raw_btn = match btn {
                        MouseButton::Left => ffi::GHOSTTY_MOUSE_BUTTON_LEFT,
                        MouseButton::Right => ffi::GHOSTTY_MOUSE_BUTTON_RIGHT,
                        MouseButton::Middle => ffi::GHOSTTY_MOUSE_BUTTON_MIDDLE,
                        MouseButton::WheelUp => ffi::GHOSTTY_MOUSE_BUTTON_FOUR,
                        MouseButton::WheelDown => ffi::GHOSTTY_MOUSE_BUTTON_FIVE,
                        MouseButton::WheelLeft => ffi::GHOSTTY_MOUSE_BUTTON_SIX,
                        MouseButton::WheelRight => ffi::GHOSTTY_MOUSE_BUTTON_SEVEN,
                    };
                    ffi::ghostty_mouse_event_set_button(self.mouse_event, raw_btn);
                }
                None => ffi::ghostty_mouse_event_clear_button(self.mouse_event),
            }

            ffi::ghostty_mouse_event_set_mods(self.mouse_event, input.mods.0);
            ffi::ghostty_mouse_event_set_position(
                self.mouse_event,
                ffi::GhosttyMousePosition {
                    x: input.x_px.max(0.0),
                    y: input.y_px.max(0.0),
                },
            );

            let mut buf = [0u8; 64];
            let mut written: usize = 0;
            let res = ffi::ghostty_mouse_encoder_encode(
                self.mouse_encoder,
                self.mouse_event,
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
                &mut written,
            );
            if res == ffi::GHOSTTY_SUCCESS && written > 0 {
                out.extend_from_slice(&buf[..written.min(buf.len())]);
            }
        }
        if input.action == MouseAction::Motion && *out == self.last_mouse_report {
            out.clear();
        } else {
            self.last_mouse_report.clone_from(out);
        }
    }

    pub fn update_render_state(&mut self) -> DirtyState {
        unsafe {
            let _ = ffi::ghostty_render_state_update(self.render_state, self.raw);
            let mut dirty: c_int = ffi::GHOSTTY_RENDER_STATE_DIRTY_FALSE;
            ffi::ghostty_render_state_get(
                self.render_state,
                ffi::GHOSTTY_RENDER_STATE_DATA_DIRTY,
                (&mut dirty as *mut c_int).cast(),
            );
            match dirty {
                ffi::GHOSTTY_RENDER_STATE_DIRTY_FALSE => DirtyState::Clean,
                ffi::GHOSTTY_RENDER_STATE_DIRTY_PARTIAL => DirtyState::Partial,
                _ => DirtyState::Full,
            }
        }
    }

    /// Extract only dirty rows (or all rows when `force_full` or global dirty is `Full`),
    /// clearing dirty flags afterward.
    pub fn snapshot_dirty(&mut self, force_full: bool) -> Option<DirtyFrame> {
        let dirty_state = self.update_render_state();
        if !force_full && dirty_state == DirtyState::Clean {
            // Rows are clean, but the cursor may still have moved (or changed visibility/style).
            let header = self.extract_dirty_frame(false, false);
            if self.has_last_defaults(&header) {
                if header.cursor == self.last_cursor {
                    return None;
                }
                self.last_cursor = header.cursor;
                return Some(header);
            }
        }
        let full = force_full || dirty_state == DirtyState::Full;
        let mut frame = self.extract_dirty_frame(full, true);
        if !full && !self.has_last_defaults(&frame) {
            frame = self.extract_dirty_frame(true, true);
        }
        self.last_cursor = frame.cursor;
        self.last_defaults = Some((frame.default_fg, frame.default_bg));
        Some(frame)
    }

    fn has_last_defaults(&self, frame: &DirtyFrame) -> bool {
        self.last_defaults == Some((frame.default_fg, frame.default_bg))
    }

    /// Current viewport header (size, default colors, cursor) with no rows.
    ///
    /// Used for updates that carry only non-row state (e.g. Kitty placement
    /// changes) while the render state is clean.
    pub fn snapshot_header(&mut self) -> DirtyFrame {
        let _ = self.update_render_state();
        let header = self.extract_dirty_frame(false, false);
        self.last_cursor = header.cursor;
        header
    }

    /// Snapshot the current viewport into a full `Frame` and clear dirty flags.
    pub fn snapshot_frame(&mut self) -> Frame {
        let _ = self.update_render_state();
        let dirty = self.extract_dirty_frame(true, true);
        let mut frame = Frame::blank(dirty.cols, dirty.rows, dirty.default_fg, dirty.default_bg);
        frame.apply_dirty_rows(dirty);
        frame
    }

    /// Capture the current viewport as trimmed plain-text lines (for `iskra capture`).
    pub fn capture_plain_text(&mut self) -> String {
        self.capture_plain_lines(None)
    }

    /// Capture either the current viewport (`max_lines: None`) or the trailing `n` lines
    /// of full scrollback + active screen (`max_lines: Some(n)`) as trimmed plain UTF-8 text.
    ///
    /// Reads directly from the terminal grid/formatter without touching `render_state` dirty flags,
    /// so captures never swallow pending incremental updates for attached GUIs.
    pub fn capture_plain_lines(&mut self, max_lines: Option<usize>) -> String {
        if let Some(limit) = max_lines {
            if limit == 0 {
                return String::new();
            }
            let Scrollbar { total, len, .. } = self.scrollbar();
            // The rows below the last line are blank: often most of the screen, seldom more.
            let mut rows = (limit as u64).saturating_add(len);
            while let Some(formatted) = self.format_rows_from(total.saturating_sub(rows)) {
                let mut lines: Vec<&str> = formatted.split('\n').map(str::trim_end).collect();
                while lines.last().is_some_and(|l| l.is_empty()) {
                    lines.pop();
                }
                if lines.len() >= limit || rows >= total {
                    let start = lines.len().saturating_sub(limit);
                    return lines[start..].join("\n");
                }
                rows = rows.saturating_mul(8);
            }
        }
        let sb = self.scrollbar();
        let end = sb.offset.saturating_add(sb.len).min(sb.total);
        let mut lines: Vec<String> = Vec::with_capacity(end.saturating_sub(sb.offset) as usize);
        for row in sb.offset..end {
            let mut line = String::new();
            if let Some(cells) = self.read_screen_row_cells(row) {
                for (text, width) in cells {
                    if matches!(width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
                        continue;
                    }
                    if text.is_empty() {
                        line.push(' ');
                    } else {
                        line.push_str(&text);
                    }
                }
            }
            lines.push(line.trim_end().to_string());
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    fn extract_dirty_frame(&mut self, full: bool, include_rows: bool) -> DirtyFrame {
        unsafe {
            let mut cols: u16 = 0;
            let mut rows: u16 = 0;
            ffi::ghostty_render_state_get(
                self.render_state,
                ffi::GHOSTTY_RENDER_STATE_DATA_COLS,
                (&mut cols as *mut u16).cast(),
            );
            ffi::ghostty_render_state_get(
                self.render_state,
                ffi::GHOSTTY_RENDER_STATE_DATA_ROWS,
                (&mut rows as *mut u16).cast(),
            );

            ffi::ghostty_render_state_colors_get(self.render_state, &mut self.cached_colors);
            let colors = &self.cached_colors;
            let default_fg: Rgb = colors.foreground.into();
            let default_bg: Rgb = colors.background.into();

            let mut cursor_visible = false;
            let mut cursor_in_viewport = false;
            ffi::ghostty_render_state_get(
                self.render_state,
                ffi::GHOSTTY_RENDER_STATE_DATA_CURSOR_VISIBLE,
                (&mut cursor_visible as *mut bool).cast(),
            );
            ffi::ghostty_render_state_get(
                self.render_state,
                ffi::GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_HAS_VALUE,
                (&mut cursor_in_viewport as *mut bool).cast(),
            );

            let cursor = if cursor_visible && cursor_in_viewport {
                let mut cx: u16 = 0;
                let mut cy: u16 = 0;
                let mut cstyle: c_int = ffi::GHOSTTY_RENDER_STATE_CURSOR_VISUAL_STYLE_BLOCK;
                ffi::ghostty_render_state_get(
                    self.render_state,
                    ffi::GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_X,
                    (&mut cx as *mut u16).cast(),
                );
                ffi::ghostty_render_state_get(
                    self.render_state,
                    ffi::GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_Y,
                    (&mut cy as *mut u16).cast(),
                );
                ffi::ghostty_render_state_get(
                    self.render_state,
                    ffi::GHOSTTY_RENDER_STATE_DATA_CURSOR_VISUAL_STYLE,
                    (&mut cstyle as *mut c_int).cast(),
                );
                let style = match cstyle {
                    ffi::GHOSTTY_RENDER_STATE_CURSOR_VISUAL_STYLE_BAR => CursorStyle::Bar,
                    ffi::GHOSTTY_RENDER_STATE_CURSOR_VISUAL_STYLE_UNDERLINE => {
                        CursorStyle::Underline
                    }
                    ffi::GHOSTTY_RENDER_STATE_CURSOR_VISUAL_STYLE_BLOCK_HOLLOW => {
                        CursorStyle::BlockHollow
                    }
                    _ => CursorStyle::Block,
                };
                let color = if colors.cursor_has_value {
                    colors.cursor.into()
                } else {
                    default_fg
                };
                Some(CursorState {
                    x: cx,
                    y: cy,
                    visible: true,
                    style,
                    color,
                })
            } else {
                None
            };

            if !include_rows {
                return DirtyFrame {
                    cols,
                    rows,
                    default_fg,
                    default_bg,
                    cursor,
                    full: false,
                    row_copies: Vec::new(),
                    dirty_rows: Vec::new(),
                };
            }

            #[derive(Clone, Copy)]
            struct ResolvedStyle {
                fg: Rgb,
                bg: Rgb,
                line: Rgb,
                /// Pre-packed wire/style flags (`bits 0..=9`, excluding `HAS_HYPERLINK` and `WIDTH`).
                flags: u16,
            }

            let default_resolved = ResolvedStyle {
                fg: default_fg,
                bg: default_bg,
                line: Rgb::default(),
                flags: 0,
            };

            let resolve_style_color = |sc: ffi::GhosttyStyleColor, fallback: Rgb| -> (Rgb, bool) {
                match sc.tag {
                    ffi::GHOSTTY_STYLE_COLOR_PALETTE => {
                        let idx = sc.value.palette as usize;
                        (colors.palette[idx].into(), true)
                    }
                    ffi::GHOSTTY_STYLE_COLOR_RGB => (sc.value.rgb.into(), true),
                    _ => (fallback, false),
                }
            };

            let mut dirty_rows: Vec<(u16, Vec<Cell>)> =
                Vec::with_capacity(if full { rows as usize } else { 8 });
            ffi::ghostty_render_state_get(
                self.render_state,
                ffi::GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&mut self.row_iter as *mut ffi::GhosttyRenderStateRowIterator).cast(),
            );

            let row_meta_keys: [c_int; 3] = [
                ffi::GHOSTTY_ROW_DATA_HYPERLINK,
                ffi::GHOSTTY_ROW_DATA_STYLED,
                ffi::GHOSTTY_ROW_DATA_WRAP_CONTINUATION,
            ];
            let cell_keys_unstyled: [c_int; 3] = [
                ffi::GHOSTTY_CELL_DATA_CONTENT_TAG,
                ffi::GHOSTTY_CELL_DATA_CODEPOINT,
                ffi::GHOSTTY_CELL_DATA_WIDE,
            ];
            let cell_keys_basic: [c_int; 4] = [
                ffi::GHOSTTY_CELL_DATA_CONTENT_TAG,
                ffi::GHOSTTY_CELL_DATA_CODEPOINT,
                ffi::GHOSTTY_CELL_DATA_WIDE,
                ffi::GHOSTTY_CELL_DATA_STYLE_ID,
            ];
            let cell_keys_with_link: [c_int; 5] = [
                ffi::GHOSTTY_CELL_DATA_CONTENT_TAG,
                ffi::GHOSTTY_CELL_DATA_CODEPOINT,
                ffi::GHOSTTY_CELL_DATA_WIDE,
                ffi::GHOSTTY_CELL_DATA_STYLE_ID,
                ffi::GHOSTTY_CELL_DATA_HAS_HYPERLINK,
            ];

            // Hoisted direct-mapped 64-slot style cache tagged with a monotonic per-row generation
            // counter (0 bytes zeroed per dirty row instead of 1 KB/row).
            let mut style_cache_gen = [0u32; 64];
            let mut style_cache_id = [0u16; 64];
            let mut style_cache_val = [default_resolved; 64];
            let mut row_gen: u32 = 0;

            let plain_blank_cell = Cell::blank(default_fg, default_bg, false);
            let mut plain_blank_raw: Option<ffi::GhosttyCell> = None;

            let mut utf8_buf = [0u8; 64];
            let clean_bool = false;
            let mut row_idx: u16 = 0;
            while ffi::ghostty_render_state_row_iterator_next(self.row_iter) {
                let mut row_dirty = full;
                if !row_dirty {
                    ffi::ghostty_render_state_row_get(
                        self.row_iter,
                        ffi::GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY,
                        (&mut row_dirty as *mut bool).cast(),
                    );
                }

                if row_dirty {
                    let mut raw_row: ffi::GhosttyRow = 0;
                    let mut row_has_hyperlink = false;
                    let mut row_has_styled = true;
                    let mut row_continues = false;
                    if ffi::ghostty_render_state_row_get(
                        self.row_iter,
                        ffi::GHOSTTY_RENDER_STATE_ROW_DATA_RAW,
                        (&mut raw_row as *mut ffi::GhosttyRow).cast(),
                    ) == ffi::GHOSTTY_SUCCESS
                    {
                        let mut vals: [*mut c_void; 3] = [
                            (&mut row_has_hyperlink as *mut bool).cast(),
                            (&mut row_has_styled as *mut bool).cast(),
                            (&mut row_continues as *mut bool).cast(),
                        ];
                        ffi::ghostty_row_get_multi(
                            raw_row,
                            3,
                            row_meta_keys.as_ptr(),
                            vals.as_mut_ptr(),
                            ptr::null_mut(),
                        );
                    }

                    row_gen = row_gen.wrapping_add(1);
                    if row_gen == 0 {
                        style_cache_gen = [0u32; 64];
                        row_gen = 1;
                    }

                    let mut row_cells_vec: Vec<Cell> = Vec::with_capacity(cols as usize);
                    ffi::ghostty_render_state_row_get(
                        self.row_iter,
                        ffi::GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                        (&mut self.row_cells as *mut ffi::GhosttyRenderStateRowCells).cast(),
                    );

                    // Within a single row/page, identical non-grapheme `raw_cell: u64` values
                    // decode to the exact same `Cell`. Short-circuiting skips `ghostty_cell_get_multi`,
                    // color FFI, UTF-8 encoding, and style lookups for repeated spaces/blanks/borders.
                    let mut prev_raw: ffi::GhosttyCell = 0;
                    let mut has_prev = false;

                    while ffi::ghostty_render_state_row_cells_next(self.row_cells) {
                        let mut raw_cell: ffi::GhosttyCell = 0;
                        ffi::ghostty_render_state_row_cells_get(
                            self.row_cells,
                            ffi::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW,
                            (&mut raw_cell as *mut ffi::GhosttyCell).cast(),
                        );

                        if has_prev
                            && raw_cell == prev_raw
                            && let Some(last) = row_cells_vec.last()
                        {
                            row_cells_vec.push(last.clone());
                            continue;
                        }
                        if plain_blank_raw == Some(raw_cell) {
                            row_cells_vec.push(plain_blank_cell.clone());
                            prev_raw = raw_cell;
                            has_prev = true;
                            continue;
                        }

                        let mut content_tag: c_int = ffi::GHOSTTY_CELL_CONTENT_CODEPOINT;
                        let mut codepoint: u32 = 0;
                        let mut wide_raw: c_int = ffi::GHOSTTY_CELL_WIDE_NARROW;
                        let mut style_id: u16 = 0;
                        let mut has_hyperlink = false;

                        if row_has_hyperlink {
                            let mut vals: [*mut c_void; 5] = [
                                (&mut content_tag as *mut c_int).cast(),
                                (&mut codepoint as *mut u32).cast(),
                                (&mut wide_raw as *mut c_int).cast(),
                                (&mut style_id as *mut u16).cast(),
                                (&mut has_hyperlink as *mut bool).cast(),
                            ];
                            ffi::ghostty_cell_get_multi(
                                raw_cell,
                                5,
                                cell_keys_with_link.as_ptr(),
                                vals.as_mut_ptr(),
                                ptr::null_mut(),
                            );
                        } else if row_has_styled {
                            let mut vals: [*mut c_void; 4] = [
                                (&mut content_tag as *mut c_int).cast(),
                                (&mut codepoint as *mut u32).cast(),
                                (&mut wide_raw as *mut c_int).cast(),
                                (&mut style_id as *mut u16).cast(),
                            ];
                            ffi::ghostty_cell_get_multi(
                                raw_cell,
                                4,
                                cell_keys_basic.as_ptr(),
                                vals.as_mut_ptr(),
                                ptr::null_mut(),
                            );
                        } else {
                            let mut vals: [*mut c_void; 3] = [
                                (&mut content_tag as *mut c_int).cast(),
                                (&mut codepoint as *mut u32).cast(),
                                (&mut wide_raw as *mut c_int).cast(),
                            ];
                            ffi::ghostty_cell_get_multi(
                                raw_cell,
                                3,
                                cell_keys_unstyled.as_ptr(),
                                vals.as_mut_ptr(),
                                ptr::null_mut(),
                            );
                        }

                        // Fast path 1: empty cell with background color only (no text, no SGR flags).
                        if content_tag == ffi::GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE {
                            let mut palette_idx: u8 = 0;
                            ffi::ghostty_cell_get(
                                raw_cell,
                                ffi::GHOSTTY_CELL_DATA_COLOR_PALETTE,
                                (&mut palette_idx as *mut u8).cast(),
                            );
                            let mut cell = Cell::blank(
                                default_fg,
                                colors.palette[palette_idx as usize].into(),
                                true,
                            );
                            cell.set_has_hyperlink(has_hyperlink);
                            row_cells_vec.push(cell);
                            prev_raw = raw_cell;
                            has_prev = true;
                            continue;
                        }
                        if content_tag == ffi::GHOSTTY_CELL_CONTENT_BG_COLOR_RGB {
                            let mut bg_raw = ffi::GhosttyColorRgb::default();
                            ffi::ghostty_cell_get(
                                raw_cell,
                                ffi::GHOSTTY_CELL_DATA_COLOR_RGB,
                                (&mut bg_raw as *mut ffi::GhosttyColorRgb).cast(),
                            );
                            let mut cell = Cell::blank(default_fg, bg_raw.into(), true);
                            cell.set_has_hyperlink(has_hyperlink);
                            row_cells_vec.push(cell);
                            prev_raw = raw_cell;
                            has_prev = true;
                            continue;
                        }

                        // Fast path 2: completely plain blank cell (~75% of typical terminal viewport).
                        if content_tag == ffi::GHOSTTY_CELL_CONTENT_CODEPOINT
                            && codepoint == 0
                            && style_id == 0
                            && !has_hyperlink
                            && wide_raw == ffi::GHOSTTY_CELL_WIDE_NARROW
                        {
                            plain_blank_raw = Some(raw_cell);
                            row_cells_vec.push(plain_blank_cell.clone());
                            prev_raw = raw_cell;
                            has_prev = true;
                            continue;
                        }

                        let width = match wide_raw {
                            ffi::GHOSTTY_CELL_WIDE_WIDE => CellWidth::Wide,
                            ffi::GHOSTTY_CELL_WIDE_SPACER_TAIL => CellWidth::SpacerTail,
                            ffi::GHOSTTY_CELL_WIDE_SPACER_HEAD => CellWidth::SpacerHead,
                            _ => CellWidth::Narrow,
                        };
                        let width_and_link = ((width as u16) << CELL_FLAG_WIDTH_SHIFT)
                            | if has_hyperlink {
                                CELL_FLAG_HAS_HYPERLINK
                            } else {
                                0
                            };

                        let is_grapheme = content_tag != ffi::GHOSTTY_CELL_CONTENT_CODEPOINT;
                        // A Kitty placeholder cell shows its image (a placement), not a glyph.
                        let text = if codepoint == KITTY_PLACEHOLDER {
                            CellText::empty()
                        } else if !is_grapheme {
                            if codepoint == 0 {
                                CellText::empty()
                            } else if codepoint < 0x80 {
                                CellText::from_ascii_byte(codepoint as u8)
                            } else if let Some(ch) = char::from_u32(codepoint) {
                                CellText::from_char(ch)
                            } else {
                                CellText::empty()
                            }
                        } else {
                            let mut gbuf = ffi::GhosttyBuffer {
                                ptr: utf8_buf.as_mut_ptr(),
                                cap: utf8_buf.len(),
                                len: 0,
                            };
                            let gres = ffi::ghostty_render_state_row_cells_get(
                                self.row_cells,
                                ffi::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                                (&mut gbuf as *mut ffi::GhosttyBuffer).cast(),
                            );
                            if gres == ffi::GHOSTTY_SUCCESS && gbuf.len > 0 {
                                CellText::from_utf8_bytes(&utf8_buf[..gbuf.len.min(utf8_buf.len())])
                            } else if gres == ffi::GHOSTTY_OUT_OF_SPACE && gbuf.len > 0 {
                                let mut dyn_buf = vec![0u8; gbuf.len];
                                let mut gbuf2 = ffi::GhosttyBuffer {
                                    ptr: dyn_buf.as_mut_ptr(),
                                    cap: dyn_buf.len(),
                                    len: 0,
                                };
                                if ffi::ghostty_render_state_row_cells_get(
                                    self.row_cells,
                                    ffi::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                                    (&mut gbuf2 as *mut ffi::GhosttyBuffer).cast(),
                                ) == ffi::GHOSTTY_SUCCESS
                                {
                                    CellText::from_utf8_bytes(
                                        &dyn_buf[..gbuf2.len.min(dyn_buf.len())],
                                    )
                                } else {
                                    CellText::empty()
                                }
                            } else {
                                CellText::empty()
                            }
                        };

                        if style_id == 0 || !row_has_styled {
                            row_cells_vec.push(Cell {
                                text,
                                fg: default_fg,
                                bg: default_bg,
                                line: Rgb::default(),
                                flags: width_and_link,
                            });
                            if !is_grapheme {
                                prev_raw = raw_cell;
                                has_prev = true;
                            } else {
                                has_prev = false;
                            }
                            continue;
                        }

                        let slot = (style_id as usize) & 63;
                        let rs = if style_cache_gen[slot] == row_gen
                            && style_cache_id[slot] == style_id
                        {
                            style_cache_val[slot]
                        } else {
                            let mut style = ffi::GhosttyStyle::default();
                            let resolved = if ffi::ghostty_render_state_row_cells_get(
                                self.row_cells,
                                ffi::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
                                (&mut style as *mut ffi::GhosttyStyle).cast(),
                            ) == ffi::GHOSTTY_SUCCESS
                            {
                                let (mut fg, _) = resolve_style_color(style.fg_color, default_fg);
                                let (mut bg, mut has_explicit_bg) =
                                    resolve_style_color(style.bg_color, default_bg);
                                if style.inverse {
                                    std::mem::swap(&mut fg, &mut bg);
                                    has_explicit_bg = true;
                                }
                                let underline = match style.underline {
                                    ffi::GHOSTTY_SGR_UNDERLINE_SINGLE => UnderlineStyle::Single,
                                    ffi::GHOSTTY_SGR_UNDERLINE_DOUBLE => UnderlineStyle::Double,
                                    ffi::GHOSTTY_SGR_UNDERLINE_CURLY => UnderlineStyle::Curly,
                                    ffi::GHOSTTY_SGR_UNDERLINE_DOTTED => UnderlineStyle::Dotted,
                                    ffi::GHOSTTY_SGR_UNDERLINE_DASHED => UnderlineStyle::Dashed,
                                    _ => UnderlineStyle::None,
                                };
                                let (line, colored) =
                                    resolve_style_color(style.underline_color, Rgb::default());
                                let colored = colored && underline != UnderlineStyle::None;
                                let line_flag = if colored { CELL_FLAG_HAS_LINE_COLOR } else { 0 };
                                ResolvedStyle {
                                    fg,
                                    bg,
                                    line: if colored { line } else { Rgb::default() },
                                    flags: line_flag
                                        | Cell::pack_flags(
                                            has_explicit_bg,
                                            style.bold,
                                            style.italic,
                                            style.faint,
                                            style.invisible,
                                            style.strikethrough,
                                            false,
                                            underline,
                                            CellWidth::Narrow,
                                        ),
                                }
                            } else {
                                default_resolved
                            };
                            style_cache_gen[slot] = row_gen;
                            style_cache_id[slot] = style_id;
                            style_cache_val[slot] = resolved;
                            resolved
                        };

                        row_cells_vec.push(Cell {
                            text,
                            fg: rs.fg,
                            bg: rs.bg,
                            line: rs.line,
                            flags: rs.flags | width_and_link,
                        });
                        if !is_grapheme {
                            prev_raw = raw_cell;
                            has_prev = true;
                        } else {
                            has_prev = false;
                        }
                    }

                    // After the cells: a cell equal to the one before it is a clone of it, and
                    // only the first one carries the mark.
                    if row_continues && let Some(first) = row_cells_vec.first_mut() {
                        first.flags |= CELL_FLAG_WRAP_CONTINUATION;
                    }
                    dirty_rows.push((row_idx, row_cells_vec));

                    ffi::ghostty_render_state_row_set(
                        self.row_iter,
                        ffi::GHOSTTY_RENDER_STATE_ROW_OPTION_DIRTY,
                        (&clean_bool as *const bool).cast(),
                    );
                }

                row_idx += 1;
            }

            let clean_dirty = ffi::GHOSTTY_RENDER_STATE_DIRTY_FALSE;
            ffi::ghostty_render_state_set(
                self.render_state,
                ffi::GHOSTTY_RENDER_STATE_OPTION_DIRTY,
                (&clean_dirty as *const c_int).cast(),
            );

            DirtyFrame {
                cols,
                rows,
                default_fg,
                default_bg,
                cursor,
                full,
                row_copies: Vec::new(),
                dirty_rows,
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe {
            for (_, mark) in self.marks.drain() {
                ffi::ghostty_tracked_grid_ref_free(mark.raw);
            }
            if !self.kitty_iter.is_null() {
                ffi::ghostty_kitty_graphics_placement_iterator_free(self.kitty_iter);
            }
            ffi::ghostty_mouse_event_free(self.mouse_event);
            ffi::ghostty_mouse_encoder_free(self.mouse_encoder);
            ffi::ghostty_key_event_free(self.key_event);
            ffi::ghostty_key_encoder_free(self.key_encoder);
            ffi::ghostty_render_state_row_cells_free(self.row_cells);
            ffi::ghostty_render_state_row_iterator_free(self.row_iter);
            ffi::ghostty_render_state_free(self.render_state);
            ffi::ghostty_terminal_free(self.raw);
            // Free `CallbackState` only after `ghostty_terminal_free` so no C callback can fire
            // after it is dropped.
            drop(Box::from_raw(self.callbacks.as_ptr()));
        }
    }
}

fn parse_terminal_pwd(terminal: ffi::GhosttyTerminal) -> Option<String> {
    let mut raw = ffi::GhosttyString::default();
    let res = unsafe {
        ffi::ghostty_terminal_get(
            terminal,
            ffi::GHOSTTY_TERMINAL_DATA_PWD,
            (&mut raw as *mut ffi::GhosttyString).cast(),
        )
    };
    if res != ffi::GHOSTTY_SUCCESS || raw.ptr.is_null() || raw.len == 0 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(raw.ptr, raw.len) };
    let s = String::from_utf8_lossy(bytes);
    let path = if let Some(rest) = s.strip_prefix("file://") {
        let (host, path) = rest.split_at(rest.find('/')?);
        if !is_this_host(host) {
            return None;
        }
        percent_decode(path)
    } else {
        s.into_owned()
    };
    if path.is_empty() { None } else { Some(path) }
}

/// Whether the host of a `file://` URI is this machine. A shell reached through ssh names its own,
/// and its directories say nothing about the ones here.
fn is_this_host(host: &str) -> bool {
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host_name().is_none_or(|this| same_host(host, &this))
}

/// The name of this machine, read anew: it can change while the daemon runs.
pub fn host_name() -> Option<String> {
    iskra_os::hostname()
}

/// Some programs give the name with its domain and some without, so one that has none matches any.
fn same_host(a: &str, b: &str) -> bool {
    let first = |name: &str| name.split('.').next().unwrap_or_default().to_string();
    a.eq_ignore_ascii_case(b)
        || ((!a.contains('.') || !b.contains('.')) && first(a).eq_ignore_ascii_case(&first(b)))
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

/// The character Ctrl is held with, and the control character it makes, for the ones another key
/// sends too (and `@`, which only Ctrl+Space does otherwise).
fn ambiguous_control(input: &KeyInput<'_>) -> Option<(char, u8)> {
    if input.mods.contains(Mods::SUPER) {
        return None;
    }
    let shift = input.mods.contains(Mods::SHIFT);
    let character = match input.utf8 {
        Some(text) => {
            let mut chars = text.chars();
            let c = chars.next().filter(|_| chars.next().is_none())?;
            // Shift+letter stays apart, Caps Lock does not count.
            if shift { c } else { c.to_ascii_lowercase() }
        }
        None if shift => return None,
        // A layout without Latin letters.
        None => match input.key {
            Key::KeyI => 'i',
            Key::KeyM => 'm',
            Key::BracketLeft => '[',
            _ => return None,
        },
    };
    let control = match character {
        '@' => 0x00,
        'i' => 0x09,
        'm' => 0x0d,
        '[' => 0x1b,
        _ => return None,
    };
    Some((character, control))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_cannot_change_the_width_of_the_pane() {
        let mut term = Terminal::new(100, 4, 10, 20).unwrap();
        for width_change in ["\x1b[?40h\x1b[?3h", "\x1b[?3l"] {
            term.vt_write(width_change.as_bytes());
            let line = "0123456789".repeat(11);
            term.vt_write(format!("\x1b[H{line}\r\nnext").as_bytes());
            let row = |y| term.extract_screen_range(y, 0, y, 99, ExtractMode::Block);
            assert_eq!(row(0), line[..100]);
            assert_eq!(row(1).trim_end(), "0123456789");
            assert_eq!(row(2).trim_end(), "next");
        }
    }

    #[test]
    fn ctrl_sends_the_control_character_of_the_layouts_key() {
        let encode = |setup: &[u8], key, mods: Mods, text: Option<&str>, unshifted: char| {
            let mut term = Terminal::new(80, 24, 10, 20).expect("terminal init");
            term.vt_write(setup);
            term.encode_key(&KeyInput {
                action: KeyAction::Press,
                key,
                mods: mods.union(Mods::CTRL),
                consumed_mods: Mods::default(),
                composing: false,
                utf8: text,
                unshifted_codepoint: unshifted as u32,
            })
        };
        let none = Mods::default();
        for (key, mods, text, unshifted, want) in [
            (Key::KeyC, none, Some("c"), 'c', &b"\x03"[..]),
            // `c` on Dvorak, `z` on a German layout, `с` on a Russian one.
            (Key::KeyI, none, Some("c"), 'c', b"\x03"),
            (Key::KeyY, none, Some("z"), 'z', b"\x1a"),
            (Key::KeyC, none, None, 'с', b"\x03"),
            (Key::KeyI, none, None, 'ш', b"\x09"),
            (Key::KeyI, none, Some("i"), 'i', b"\x09"),
            (Key::KeyM, none, Some("m"), 'm', b"\x0d"),
            (Key::BracketLeft, none, Some("["), '[', b"\x1b"),
            (Key::BracketLeft, Mods::ALT, Some("["), '[', b"\x1b\x1b"),
            (Key::BracketRight, none, Some("]"), ']', b"\x1d"),
            (Key::Backslash, none, Some("\\"), '\\', b"\x1c"),
            (Key::Space, none, Some(" "), ' ', b"\x00"),
            (Key::Digit2, Mods::SHIFT, Some("@"), '2', b"\x00"),
            (Key::Digit6, Mods::SHIFT, Some("^"), '6', b"\x1e"),
            (Key::Minus, Mods::SHIFT, Some("_"), '-', b"\x1f"),
            (Key::Slash, Mods::SHIFT, Some("?"), '/', b"\x7f"),
            (Key::KeyI, Mods::CAPS_LOCK, Some("I"), 'i', b"\x09"),
            // Told apart from Ctrl+I, as before.
            (Key::KeyI, Mods::SHIFT, Some("I"), 'i', b"\x1b[105;6u"),
        ] {
            let got = encode(b"", key, mods, text, unshifted);
            assert_eq!(got, want, "{key:?} {text:?}");
        }
        // A program that asked for more gets more: Kitty keyboard flags, modifyOtherKeys.
        let i = |setup| encode(setup, Key::KeyI, none, Some("i"), 'i');
        assert_eq!(i(b"\x1b[>1u"), b"\x1b[105;5u");
        assert_eq!(i(b"\x1b[>4;2m"), b"\x1b[27;5;105~");
    }

    #[test]
    fn a_row_a_line_soft_wrapped_onto_is_marked_as_its_continuation() {
        let mut term = Terminal::new(10, 4, 10, 20).expect("terminal init");
        // Thirteen characters on ten columns wrap; the line after a newline starts afresh.
        term.vt_write(b"0123456789abc\r\nnext");
        let frame = term.snapshot_frame();
        assert!(!frame.row_continues_previous(0));
        assert!(frame.row_continues_previous(1));
        assert!(!frame.row_continues_previous(2));
        // The mark is the row's, not the text's: the row hash the GUI shapes by ignores it.
        let mut unmarked = frame.clone();
        unmarked.cells[10].flags &= !CELL_FLAG_WRAP_CONTINUATION;
        unmarked.refresh_row_metadata();
        assert_eq!(unmarked.row_hash(1), frame.row_hash(1));

        // A row that fills up reports the wrap once the next character lands on the next row.
        let mut term = Terminal::new(10, 4, 10, 20).expect("terminal init");
        term.vt_write(b"0123456789");
        let full = term.snapshot_dirty(false).expect("first frame");
        let mut frame = Frame::blank(full.cols, full.rows, full.default_fg, full.default_bg);
        frame.apply_dirty_rows(full);
        assert!(!frame.row_continues_previous(1));
        term.vt_write(b"a");
        frame.apply_dirty_rows(
            term.snapshot_dirty(false)
                .expect("the wrapped row is dirty"),
        );
        assert!(frame.row_continues_previous(1));

        // Erasing the end of the first row cuts the line in two again.
        term.vt_write(b"\x1b[1;5H\x1b[K");
        frame.apply_dirty_rows(term.snapshot_dirty(false).expect("both rows are dirty"));
        assert!(!frame.row_continues_previous(1));
    }

    #[test]
    fn extracting_a_range_joins_the_rows_of_a_soft_wrapped_line() {
        let mut term = Terminal::new(10, 4, 10, 20).expect("terminal init");
        term.vt_write(b"see /tmp/a-long/path ok\r\nnext");
        // `see /tmp/a` · `-long/path` · ` ok` · `next`
        assert_eq!(
            term.extract_screen_range(0, 4, 1, 9, ExtractMode::Char),
            "/tmp/a-long/path"
        );
        assert_eq!(
            term.extract_screen_range(0, 0, 3, 9, ExtractMode::Line),
            "see /tmp/a-long/path ok\nnext"
        );
        // A block is the grid's columns, row by row.
        assert_eq!(
            term.extract_screen_range(0, 4, 1, 5, ExtractMode::Block),
            "/t\ng/"
        );
    }

    #[test]
    fn writes_polish_utf8_and_reads_render_state() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        term.vt_write("zażółć gęślą jaźń".as_bytes());
        assert_ne!(term.update_render_state(), DirtyState::Clean);

        let frame = term.snapshot_frame();
        assert_eq!(frame.cols, 40);
        assert_eq!(frame.rows, 10);
        let row0: String = (0..17)
            .map(|c| frame.cell(0, c).unwrap().text.as_str())
            .collect();
        assert_eq!(row0, "zażółć gęślą jaźń");
        assert_eq!(term.update_render_state(), DirtyState::Clean);
    }

    #[test]
    fn cursor_only_move_is_reported() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        term.vt_write(b"> abc");
        let first = term.snapshot_dirty(false).expect("initial dirty");
        assert_eq!(first.cursor.map(|c| c.x), Some(5));
        // A trailing space typed into a TUI prompt is often rendered as a bare cursor move.
        term.vt_write(b"\x1b[C");
        let moved = term.snapshot_dirty(false);
        let moved = moved.expect("cursor-only move must produce an update");
        assert!(moved.dirty_rows.is_empty());
        assert_eq!(moved.cursor.map(|c| c.x), Some(6));
        // Unchanged cursor on a clean screen stays a no-op.
        assert!(term.snapshot_dirty(false).is_none());
        // Hiding the cursor (DECTCEM) is also a cursor-only change.
        term.vt_write(b"\x1b[?25l");
        let hidden = term
            .snapshot_dirty(false)
            .expect("cursor hide must produce an update");
        assert_eq!(hidden.cursor, None);
    }

    #[test]
    fn encodes_kitty_shift_enter_and_ctrl_enter() {
        let mut term = Terminal::new(80, 24, 10, 20).expect("terminal init");
        // Enable Kitty keyboard protocol disambiguate mode (CSI > 1 u).
        term.vt_write(b"\x1b[>1u");
        assert_eq!(term.kitty_keyboard_flags(), 1);

        let shift_enter = term.encode_key(&KeyInput {
            action: KeyAction::Press,
            key: Key::Enter,
            mods: Mods::SHIFT,
            consumed_mods: Mods::default(),
            composing: false,
            utf8: None,
            unshifted_codepoint: 0,
        });
        assert_eq!(shift_enter, b"\x1b[13;2u");

        let ctrl_enter = term.encode_key(&KeyInput {
            action: KeyAction::Press,
            key: Key::Enter,
            mods: Mods::CTRL,
            consumed_mods: Mods::default(),
            composing: false,
            utf8: None,
            unshifted_codepoint: 0,
        });
        assert_eq!(ctrl_enter, b"\x1b[13;5u");
    }

    #[test]
    fn in_band_size_reports_follow_mode_2048() {
        let replies = |term: &mut Terminal| -> Vec<u8> {
            term.take_pty_writes().into_iter().flatten().collect()
        };
        let mut term = Terminal::new(80, 24, 10, 20).expect("terminal init");
        term.resize(90, 30, 10, 20);
        assert_eq!(replies(&mut term), b"", "no report before the app asks");

        // Setting the mode reports the size as it is: rows, columns, height and width in px.
        term.vt_write(b"\x1b[?2048h");
        assert_eq!(replies(&mut term), b"\x1b[48;30;90;600;900t");
        term.vt_write(b"still on");
        assert_eq!(replies(&mut term), b"");

        // Each resize reports the new size in the same form.
        term.resize(120, 40, 10, 20);
        assert_eq!(replies(&mut term), b"\x1b[48;40;120;800;1200t");

        // Off, then on again: silent while off, and a fresh report when set.
        term.vt_write(b"\x1b[?2048l");
        term.resize(80, 24, 10, 20);
        assert_eq!(replies(&mut term), b"");
        term.vt_write(b"\x1b[?2048h");
        assert_eq!(replies(&mut term), b"\x1b[48;24;80;480;800t");

        // Same-chunk off -> on toggle emits a fresh report.
        term.vt_write(b"\x1b[?2048l\x1b[?2048h");
        assert_eq!(replies(&mut term), b"\x1b[48;24;80;480;800t");

        // Startup probe (`CSI ? 2048 h` + DA1 `CSI c`) replies with the size report before DA1.
        term.vt_write(b"\x1b[?2048l");
        let _ = replies(&mut term);
        term.vt_write(b"\x1b[?1004;2048h\x1b[c");
        let writes = term.take_pty_writes();
        assert!(writes.len() >= 2, "expected size report + DA1: {writes:?}");
        assert_eq!(writes[0], b"\x1b[48;24;80;480;800t");
        assert!(
            writes[1].starts_with(b"\x1b[?"),
            "expected DA1 after size report: {writes:?}"
        );

        // DECRQM (`CSI ? 2048 $ p`) must not spuriously emit a size report.
        term.vt_write(b"\x1b[?2048l");
        let _ = replies(&mut term);
        term.vt_write(b"\x1b[?2048$p");
        let decrqm = replies(&mut term);
        assert!(
            !decrqm.windows(b"\x1b[48;".len()).any(|w| w == b"\x1b[48;"),
            "DECRQM must not emit an in-band size report: {decrqm:?}"
        );

        // Chunk-split `CSI ? 2048 h` still emits the initial report.
        term.vt_write(b"\x1b[?20");
        assert_eq!(replies(&mut term), b"");
        term.vt_write(b"48h");
        assert_eq!(replies(&mut term), b"\x1b[48;24;80;480;800t");
    }

    #[test]
    fn responds_to_xtversion_and_focus_reporting() {
        let mut term = Terminal::new(80, 24, 10, 20).expect("terminal init");
        term.vt_write(b"\x1b[>q");
        let writes = term.take_pty_writes();
        let version = concat!("iskra ", env!("CARGO_PKG_VERSION")).as_bytes();
        assert!(
            writes
                .iter()
                .any(|w| w.windows(version.len()).any(|s| s == version)),
            "expected XTVERSION response, got: {writes:?}"
        );

        assert!(term.encode_focus(true).is_none());
        term.vt_write(b"\x1b[?1004h");
        assert_eq!(
            term.encode_focus(true).as_deref(),
            Some(b"\x1b[I".as_slice())
        );
        assert_eq!(
            term.encode_focus(false).as_deref(),
            Some(b"\x1b[O".as_slice())
        );
    }

    #[test]
    fn encodes_sgr_mouse_and_tracks_osc7_pwd() {
        let mut term = Terminal::new(80, 24, 10, 20).expect("terminal init");
        assert!(!term.mouse_tracking_enabled());

        // Enable normal mouse tracking (1000) + SGR encoding (1006).
        term.vt_write(b"\x1b[?1000h\x1b[?1006h");
        assert!(term.mouse_tracking_enabled());

        // Click at cell (col=2, row=3) -> pixel (25.0, 65.0), 1-based SGR is (3, 4).
        let press = term.encode_mouse(&MouseInput {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            mods: Mods::default(),
            x_px: 25.0,
            y_px: 65.0,
            any_button_pressed: true,
        });
        assert_eq!(press, b"\x1b[<0;3;4M");

        let release = term.encode_mouse(&MouseInput {
            action: MouseAction::Release,
            button: Some(MouseButton::Left),
            mods: Mods::default(),
            x_px: 25.0,
            y_px: 65.0,
            any_button_pressed: false,
        });
        assert_eq!(release, b"\x1b[<0;3;4m");

        // OSC 7 pwd reporting with percent-encoded space.
        term.vt_write(b"\x1b]7;file://localhost/home/u/my%20dir\x07");
        assert_eq!(term.pwd().as_deref(), Some("/home/u/my dir"));
        let this = host_name().expect("a host name");
        term.vt_write(format!("\x1b]7;file://{this}/srv\x07").as_bytes());
        assert_eq!(term.pwd().as_deref(), Some("/srv"));
        term.vt_write(b"\x1b]7;file://another-machine.example/srv/app\x07");
        assert_eq!(term.pwd(), None, "a directory of another machine");

        assert!(same_host("Box", "box.example.org"));
        assert!(!same_host("box.example.com", "box.example.org"));
        assert!(!same_host("box", "box2"));
    }

    #[test]
    fn motion_inside_a_cell_is_reported_once() {
        let mut term = Terminal::new(80, 24, 10, 20).expect("terminal init");
        let mut move_to = |modes: &str, x_px: f32| {
            term.vt_write(modes.as_bytes());
            let report = term.encode_mouse(&MouseInput {
                action: MouseAction::Motion,
                button: None,
                mods: Mods::default(),
                x_px,
                y_px: 65.0,
                any_button_pressed: false,
            });
            String::from_utf8(report).expect("text")
        };
        assert_eq!(move_to("\x1b[?1003h\x1b[?1006h", 25.0), "\x1b[<35;3;4M");
        assert_eq!(move_to("", 26.0), "");
        assert_eq!(move_to("", 35.0), "\x1b[<35;4;4M");
        assert_eq!(move_to("", 25.0), "\x1b[<35;3;4M");
        // Reported by the pixel, every one counts.
        assert_eq!(move_to("\x1b[?1016h", 25.0), "\x1b[<35;25;65M");
        assert_eq!(move_to("", 26.0), "\x1b[<35;26;65M");
        // The next program does not know what this one was told.
        assert_eq!(move_to("\x1b[?1003l", 26.0), "");
        assert_eq!(move_to("\x1b[?1003h", 26.0), "\x1b[<35;26;65M");
    }

    #[test]
    fn handles_osc52_osc8_notifications_progress_bell_color_scheme_and_osc133() {
        let mut term = Terminal::new(80, 5, 10, 20).expect("terminal init");

        // OSC 52 clipboard write ("hello world" = aGVsbG8gd29ybGQ=).
        term.vt_write(b"\x1b]52;c;aGVsbG8gd29ybGQ=\x07");
        // OSC 9 & OSC 777 desktop notifications.
        term.vt_write(b"\x1b]9;build finished\x07");
        term.vt_write(b"\x1b]777;notify;cargo;all tests passed\x07");
        // OSC 9;4 determinate progress (42%) then remove.
        term.vt_write(b"\x1b]9;4;1;42\x07");
        term.vt_write(b"\x1b]9;4;0\x07");
        // BEL.
        term.vt_write(b"\x07");
        // OSC 7 pwd change.
        term.vt_write(b"\x1b]7;file://localhost/tmp/demo\x07");

        let events = term.take_events();
        assert!(events.contains(&TerminalEvent::ClipboardWrite {
            location: ClipboardLocation::Standard,
            text: "hello world".to_string(),
        }));
        assert!(events.contains(&TerminalEvent::DesktopNotification {
            title: String::new(),
            body: "build finished".to_string(),
        }));
        assert!(events.contains(&TerminalEvent::DesktopNotification {
            title: "cargo".to_string(),
            body: "all tests passed".to_string(),
        }));
        assert!(
            events.contains(&TerminalEvent::ProgressReport(ProgressReport {
                state: ProgressState::Set,
                progress: Some(42),
            }))
        );
        assert!(
            events.contains(&TerminalEvent::ProgressReport(ProgressReport {
                state: ProgressState::Remove,
                progress: None,
            }))
        );
        assert!(events.contains(&TerminalEvent::Bell));
        assert!(events.contains(&TerminalEvent::PwdChanged(Some("/tmp/demo".to_string()))));

        // CSI ? 996 n dark color scheme query -> CSI ? 997 ; 1 n.
        term.vt_write(b"\x1b[?996n");
        let writes = term.take_pty_writes();
        assert!(
            writes.iter().any(|w| w == b"\x1b[?997;1n"),
            "expected dark color scheme report, got {writes:?}"
        );

        // OSC 8 hyperlink: cell metadata + grid_ref URI lookup.
        term.vt_write(b"\x1b]8;;https://example.org/docs\x07click\x1b]8;;\x07 plain");
        let frame = term.snapshot_frame();
        assert!(frame.cell(0, 0).unwrap().has_hyperlink());
        assert!(frame.cell(0, 4).unwrap().has_hyperlink());
        assert!(!frame.cell(0, 6).unwrap().has_hyperlink());
        assert_eq!(
            term.hyperlink_at_viewport(2, 0).as_deref(),
            Some("https://example.org/docs")
        );
        assert_eq!(term.hyperlink_at_viewport(6, 0), None);

        // OSC 133 semantic prompt marks across scrollback + prompt jump.
        term.vt_write(b"\r\n\x1b]133;A\x07prompt1$ \x1b]133;B\x07cmd1\r\n");
        for i in 0..8 {
            term.vt_write(format!("out {i}\r\n").as_bytes());
        }
        term.vt_write(b"\x1b]133;A\x07prompt2$ \x1b]133;B\x07");
        assert!(term.viewport_active());
        assert!(term.jump_to_prompt(-1));
        assert!(!term.viewport_active());
        let scrolled = term.snapshot_frame();
        let top_line: String = (0..8)
            .map(|c| scrolled.cell(0, c).unwrap().text.as_str())
            .collect();
        assert_eq!(top_line, "prompt1$");
        assert!(term.jump_to_prompt(1));
    }

    #[test]
    fn batched_extraction_resolves_styles_palette_inverse_bg_and_graphemes() {
        let mut term = Terminal::new(40, 4, 10, 20).expect("terminal init");
        // Truecolor fg+bg + bold + curly underline, inverse, 256-palette bg-only spaces,
        // wide CJK, and combining grapheme cluster.
        term.vt_write(
            concat!(
                "\x1b[1;4:3;38;2;10;20;30;48;2;40;50;60mAB",
                "\x1b[0;7mX",
                "\x1b[0;48;5;196m  ",
                "\x1b[0m中e\u{0301}"
            )
            .as_bytes(),
        );
        let frame = term.snapshot_frame();
        assert!(frame.row_has_decor(0));
        assert!(!frame.row_has_decor(1));

        let a = frame.cell(0, 0).unwrap();
        assert_eq!(a.text.as_str(), "A");
        assert_eq!(a.fg, Rgb::new(10, 20, 30));
        assert_eq!(a.bg, Rgb::new(40, 50, 60));
        assert!(a.has_explicit_bg() && a.bold() && a.underline() == UnderlineStyle::Curly);

        let b = frame.cell(0, 1).unwrap();
        assert_eq!(b.text.as_str(), "B");
        assert_eq!(b.fg, a.fg);
        assert_eq!(b.bg, a.bg);
        assert!(b.bold() && b.underline() == UnderlineStyle::Curly);

        let x = frame.cell(0, 2).unwrap();
        assert_eq!(x.text.as_str(), "X");
        assert!(x.has_explicit_bg());
        assert_eq!(x.fg, frame.default_bg);
        assert_eq!(x.bg, frame.default_fg);

        let bg_only = frame.cell(0, 3).unwrap();
        assert!(bg_only.has_explicit_bg());
        assert_ne!(bg_only.bg, frame.default_bg);

        let cjk = frame.cell(0, 5).unwrap();
        assert_eq!(cjk.text.as_str(), "中");
        assert_eq!(cjk.width(), CellWidth::Wide);
        assert_eq!(frame.cell(0, 6).unwrap().width(), CellWidth::SpacerTail);

        let comb = frame.cell(0, 7).unwrap();
        assert_eq!(comb.text.as_str(), "e\u{0301}");
    }

    #[test]
    fn color_scheme_query_tracks_dark_and_light_themes() {
        let mut term = Terminal::new(40, 4, 10, 20).expect("terminal init");
        // Default kanagawa is dark: CSI ? 996 n -> CSI ? 997 ; 1 n
        term.vt_write(b"\x1b[?996n");
        let dark_resp: Vec<u8> = term.take_pty_writes().into_iter().flatten().collect();
        assert_eq!(dark_resp, b"\x1b[?997;1n");

        // Switch to a light background theme -> CSI ? 997 ; 2 n
        let mut light = Theme::kanagawa();
        light.background = Rgb::new(0xef, 0xf1, 0xf5);
        light.foreground = Rgb::new(0x4c, 0x4f, 0x69);
        assert!(light.is_light());
        term.set_theme(&light);
        term.vt_write(b"\x1b[?996n");
        let light_resp: Vec<u8> = term.take_pty_writes().into_iter().flatten().collect();
        assert_eq!(light_resp, b"\x1b[?997;2n");
    }

    #[test]
    fn a_program_that_asked_is_told_when_the_terminal_turns_light() {
        let mut term = Terminal::new(40, 4, 10, 20).expect("terminal init");
        let mut light = Theme::kanagawa();
        light.background = Rgb::new(0xef, 0xf1, 0xf5);
        light.foreground = Rgb::new(0x4c, 0x4f, 0x69);
        term.set_theme(&light);
        assert!(term.take_pty_writes().is_empty());

        term.vt_write(b"\x1b[?2031h");
        term.set_theme(&light);
        assert!(term.take_pty_writes().is_empty());
        term.set_theme(&Theme::kanagawa());
        assert_eq!(term.take_pty_writes(), [b"\x1b[?997;1n".to_vec()]);
        term.set_theme(&light);
        assert_eq!(term.take_pty_writes(), [b"\x1b[?997;2n".to_vec()]);
    }

    #[test]
    fn new_default_colors_send_every_row_again() {
        let mut term = Terminal::new(20, 3, 10, 20).expect("terminal init");
        term.vt_write(b"one\r\ntwo\r\n");
        term.snapshot_dirty(true).expect("first snapshot");
        assert!(term.snapshot_dirty(false).is_none());
        let theme = Theme::kanagawa();
        for (bytes, fg, bg) in [
            (&b"\x1b[?5h"[..], theme.background, theme.foreground),
            // Together with a row that changed.
            (b"\x1b[?5l$ ", theme.foreground, theme.background),
            (
                b"\x1b]11;#ff0000\x07",
                theme.foreground,
                Rgb::new(255, 0, 0),
            ),
            (b"\x1b]111\x07", theme.foreground, theme.background),
        ] {
            term.vt_write(bytes);
            let frame = term.snapshot_dirty(false).expect("changed colors");
            assert_eq!((frame.default_fg, frame.default_bg), (fg, bg));
            assert_eq!(frame.dirty_rows.len(), 3);
            assert_eq!(frame.dirty_rows[0].1[0].fg, fg);
            assert!(term.snapshot_dirty(false).is_none());
        }
    }

    #[test]
    fn marks_do_not_outlive_an_erased_scrollback() {
        for split in [false, true] {
            let mut term = Terminal::new(20, 4, 10, 20).expect("terminal init");
            let old = term.mark_cursor_row().expect("mark");
            term.vt_write(b"\r\n\n\n\n\n\n");
            let on_screen = term.mark_cursor_row().expect("mark");
            assert_eq!(term.mark_row(old), Some(0));

            // The alternate screen has no scrollback, and its erasure is not the shell's.
            term.vt_write(b"\x1b[?1049h\x1b[3J\x1b[?1049l");
            assert_eq!(term.mark_row(old), Some(0));

            if split {
                for byte in b"\x1b[3J" {
                    term.vt_write(&[*byte]);
                }
            } else {
                term.vt_write(b"\x1b[3mx\x1b[3J");
            }
            assert_eq!(term.mark_row(old), None);
            assert_eq!(term.mark_row(on_screen), Some(3));
            assert_eq!(term.mark_count(), 1);
        }
    }

    #[test]
    fn scrollback_keeps_as_many_lines_as_configured() {
        let filled = |lines: usize| {
            let mut term = Terminal::new_with_config(200, 50, 10, 20, &Theme::kanagawa(), lines)
                .expect("terminal init");
            for n in 0..30_000 {
                term.vt_write(format!("line {n}\r\n").as_bytes());
            }
            term
        };
        // Whole pages of rows are dropped, so the count stays within one of them.
        let mut term = filled(20_000);
        let total = term.scrollbar().total;
        assert!((19_000..=21_000).contains(&total), "kept {total} rows");

        // A lower limit applies at once, and none at all keeps only the screen.
        term.set_scrollback_lines(5_000);
        let total = term.scrollbar().total;
        assert!((4_000..=6_000).contains(&total), "kept {total} rows");
        let total = filled(0).scrollbar().total;
        assert_eq!(total, 50, "no scrollback");
    }

    #[test]
    fn history_is_read_and_searched_for_stops_with_the_viewport_left_on_the_active_area() {
        let mut term = Terminal::new(32, 4, 10, 20).expect("terminal init");
        term.vt_write(
            b"\x1b]133;A\x07first$ \x1b]133;B\x07\x1b]8;;https://example.org/a\x07link\x1b]8;;\x07\r\n",
        );
        for i in 0..10 {
            term.vt_write(format!("line {i:02}\r\n").as_bytes());
        }
        let row_text = |frame: &DirtyFrame, y: usize| -> String {
            frame.dirty_rows[y]
                .1
                .iter()
                .map(|c| c.text.as_str())
                .collect()
        };
        let live_before = term.snapshot_dirty(true).expect("full frame");

        let (view, sb) = term.with_viewport_at(0, |t| {
            (t.snapshot_dirty(true).expect("full frame"), t.scrollbar())
        });
        assert_eq!(sb.offset, 0);
        assert!(row_text(&view, 0).starts_with("first$"));
        assert!(view.cursor.is_none(), "the cursor is below the view");
        assert!(term.viewport_active());
        let live_after = term.snapshot_dirty(true).expect("full frame");
        assert_eq!(live_after.cursor, live_before.cursor);
        for y in 0..4 {
            assert_eq!(row_text(&live_after, y), row_text(&live_before, y));
        }
        assert!(row_text(&live_after, 2).starts_with("line 09"));

        assert_eq!(
            term.hyperlink_at_screen(8, 0).as_deref(),
            Some("https://example.org/a")
        );
        assert_eq!(term.hyperlink_at_screen(0, 0), None);
        assert_eq!(term.hyperlink_at_viewport(8, 0), None);

        let bottom = sb.total - sb.len;
        assert_eq!(term.jump_target(bottom, -1, &[]), Some(0));
        assert_eq!(term.jump_target(bottom, -1, &[3]), Some(3));
        assert_eq!(term.jump_target(0, -1, &[]), None);
        assert_eq!(term.jump_target(0, 1, &[]), Some(bottom));
        assert_eq!(term.jump_target(bottom, 1, &[]), None);
        assert!(term.viewport_active());
    }

    #[test]
    fn a_search_finds_text_that_wraps() {
        let mut term = Terminal::new(10, 4, 10, 20).expect("terminal init");
        let mut found = |text: &str, query: &str| -> Vec<(u64, u16, u16)> {
            term.vt_write(format!("\x1b[H\x1b[2J\x1b[3J{text}").as_bytes());
            let (found, _) = term.search_scrollback(query, None, (0, 0), 100);
            found
                .iter()
                .map(|m| (m.row, m.start_col, m.end_col))
                .collect()
        };
        assert_eq!(found("see src/Main.rs", "src/main"), [(0, 4, 9)]);
        assert_eq!(found("see src/Main.rs", "src/Main.rs"), [(0, 4, 9)]);
        assert_eq!(found("see src/Main.rs", "src/MAIN"), []);
        // Not when the lines only follow each other.
        assert_eq!(found("see src/Ma\r\nin.rs", "src/main"), []);
        // Over a whole row, and from the last column.
        assert_eq!(
            found("012345678abcdefghijklmn", "abcdefghijklmn"),
            [(0, 9, 9)]
        );
        // The search goes on after the end of a match: "aaaa" is there three times.
        assert_eq!(
            found("aaaaaaaaaaaaaa", "aaaa"),
            [(0, 0, 3), (0, 4, 7), (0, 8, 9)]
        );
        // A space at the end of a row is one, and a wide character that did not fit leaves none.
        assert_eq!(found("long lines wrap", "s w"), [(0, 9, 9)]);
        assert_eq!(found("the lines w rap", "s w r"), [(0, 8, 9)]);
        assert_eq!(found("the word 中文", "d 中文"), [(0, 7, 8)]);
        assert_eq!(found("the words中文", "S中"), []);
        assert_eq!(found("the words中文", "s中"), [(0, 8, 8)]);
        assert_eq!(found("żółty wąż ŻÓŁĆ", "ż żółć"), [(0, 8, 9)]);
    }

    #[test]
    fn a_search_reads_the_screen_as_it_is_now() {
        let mut term = Terminal::new(20, 4, 10, 20).expect("terminal init");
        let rows = |term: &mut Terminal, query: &str| -> Vec<u64> {
            let (found, _) = term.search_scrollback(query, None, (0, 0), 100);
            found.iter().map(|m| m.row).collect()
        };
        term.vt_write("needle\r\n".as_bytes());
        assert_eq!(rows(&mut term, "need"), [0]);
        assert_eq!(rows(&mut term, "needle"), [0]);
        term.vt_write("żółć ąęśżźń needle\r\n".as_bytes());
        assert_eq!(rows(&mut term, "needle"), [0, 1]);
        // Each half of the second line gets a row.
        term.resize(12, 4, 10, 20);
        assert_eq!(rows(&mut term, "needle"), [0, 2]);
        term.forget_search();
        assert_eq!(rows(&mut term, "needle"), [0, 2]);
    }

    #[test]
    fn the_last_lines_are_the_end_of_the_whole_text() {
        let text = |term: &mut Terminal, lines| term.capture_plain_lines(Some(lines));
        let mut term = Terminal::new(20, 5, 10, 20).expect("terminal init");
        assert_eq!(text(&mut term, 3), "");
        for i in 0..60 {
            // Blank lines too, wide characters up to the edge, and a line of two rows.
            term.vt_write(
                match i % 4 {
                    0 => format!("line {i}\r\n"),
                    1 => "\r\n".to_string(),
                    2 => "中文中文中文中文中文\r\n".to_string(),
                    _ => format!("{i} is longer than one row\r\n"),
                }
                .as_bytes(),
            );
        }
        // A screen and more of nothing below it.
        for blank in [0, 40] {
            term.vt_write("\r\n".repeat(blank).as_bytes());
            let all = text(&mut term, usize::MAX);
            let all: Vec<&str> = all.split('\n').collect();
            assert_eq!(all.len(), 75);
            for n in 1..=all.len() {
                assert_eq!(text(&mut term, n), all[all.len() - n..].join("\n"), "{n}");
            }
        }
    }

    #[test]
    fn scrollback_search_scrollbar_and_range_extraction() {
        let mut term = Terminal::new(32, 4, 10, 20).expect("terminal init");
        for i in 0..10 {
            term.vt_write(format!("line {i:02} alpha Beta 中x\r\n").as_bytes());
        }
        let sb = term.scrollbar();
        assert!(
            sb.total >= 10,
            "expected scrollback total >= 10, got {sb:?}"
        );
        assert_eq!(sb.len, 4);
        assert!(term.viewport_active());

        // Smart-case lowercase query matches both `Beta` and `beta`.
        let (matches, truncated) = term.search_scrollback("beta", None, (0, 0), 100);
        assert!(!truncated);
        assert_eq!(matches.len(), 10);
        assert_eq!(matches[0].row, 0);
        assert_eq!(matches[0].start_col, 14);
        assert_eq!(matches[0].end_col, 17);

        // Smart-case uppercase query is case-sensitive.
        let (upper_miss, _) = term.search_scrollback("BETA", None, (0, 0), 100);
        assert!(upper_miss.is_empty());
        let (upper_hit, _) = term.search_scrollback("Beta", None, (0, 0), 100);
        assert_eq!(upper_hit.len(), 10);

        // Non-ASCII + wide CJK column calculation.
        let (cjk_matches, _) = term.search_scrollback("中x", None, (0, 0), 100);
        assert_eq!(cjk_matches.len(), 10);
        assert_eq!(cjk_matches[0].start_col, 19);
        assert_eq!(cjk_matches[0].end_col, 21);

        // More matches than asked for: the ones around the position, not the first.
        let mut rows = |around, max| {
            let (found, cut) = term.search_scrollback("beta", None, around, max);
            assert!(cut);
            found.iter().map(|m| m.row).collect::<Vec<_>>()
        };
        assert_eq!(rows((9, 31), 4), [6, 7, 8, 9]);
        assert_eq!(rows((5, 14), 4), [3, 4, 5, 6]);
        assert_eq!(rows((0, 0), 4), [0, 1, 2, 3]);

        // Scroll to top & scroll_to_row.
        term.scroll_top();
        assert_eq!(term.scrollbar().offset, 0);
        assert!(!term.viewport_active());

        term.scroll_to_row(3);
        assert_eq!(term.scrollbar().offset, 3);

        // Extract char, line, and block ranges spanning beyond the 4-row viewport.
        let char_txt = term.extract_screen_range(0, 8, 5, 12, ExtractMode::Char);
        assert!(char_txt.starts_with("alpha Beta 中x\nline 01"));
        assert!(char_txt.ends_with("line 05 alpha"));

        let line_txt = term.extract_screen_range(1, 0, 2, 0, ExtractMode::Line);
        assert_eq!(line_txt, "line 01 alpha Beta 中x\nline 02 alpha Beta 中x");

        let block_txt = term.extract_screen_range(0, 5, 2, 6, ExtractMode::Block);
        assert_eq!(block_txt, "00\n01\n02");

        // Scrollback tail capture.
        let tail = term.capture_plain_lines(Some(3));
        assert_eq!(
            tail,
            "line 07 alpha Beta 中x\nline 08 alpha Beta 中x\nline 09 alpha Beta 中x"
        );
    }

    #[test]
    fn osc_7502_turns_mark_rows_that_follow_scrollback_and_serve_as_jump_stops() {
        let mut term = Terminal::new_with_config(20, 4, 10, 20, &Theme::kanagawa(), 1000)
            .expect("terminal init");

        // Probe before DA1 answers 7502 first.
        term.vt_write(b"\x1b]7502;?\x07\x1b[c");
        let writes = term.take_pty_writes();
        assert_eq!(writes[0], osc7502::PROBE_RESPONSE);

        // Three lines of output, then a begin in the middle of a chunk: the mark is the row the
        // cursor is on right after the sequence (row 3), not where the chunk ends.
        let data = osc7501::encode_b64("I fixed it.\n".as_bytes());
        term.vt_write(
            b"a\r\nb\r\nc\r\n\x1b]7502;t=begin:id=1:app=claude-code\x1b\\reply\r\nmore\r\n\
              \x1b]7502;t=da",
        );
        // 8-bit ST (0x9c) on the data chunk.
        let mut tail = format!("ta:id=1:seq=0:d={data}").into_bytes();
        tail.push(0x9c);
        tail.extend_from_slice(b"\x1b]7502;t=end:id=1:n=12\x07");
        term.vt_write(&tail);
        let events = term.take_events();
        let turn: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                TerminalEvent::AgentTurn(m) => Some(m.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(turn.len(), 3, "{events:?}");
        let TurnMessage::Begin {
            mark: Some(mark),
            ref app,
            ..
        } = turn[0]
        else {
            panic!("begin without mark: {turn:?}");
        };
        assert_eq!(app.as_deref(), Some("claude-code"));
        assert_eq!(
            turn[1],
            TurnMessage::Data {
                id: "1".into(),
                seq: 0,
                data: b"I fixed it.\n".to_vec()
            }
        );
        let TurnMessage::End {
            id: ref end_id,
            n: Some(12),
            mark: Some(end_mark),
        } = turn[2]
        else {
            panic!("end without mark: {turn:?}");
        };
        assert_eq!(end_id, "1");
        assert_eq!(term.mark_row(mark), Some(3));
        assert_eq!(term.mark_row(end_mark), Some(5));

        // Scrolling into scrollback keeps the mark on the same content row.
        for i in 0..10 {
            term.vt_write(format!("line {i}\r\n").as_bytes());
        }
        assert_eq!(term.mark_row(mark), Some(3));
        assert_eq!(term.mark_row(end_mark), Some(5));
        let row_text = term.extract_screen_range(3, 0, 3, 19, ExtractMode::Line);
        assert_eq!(row_text.trim_end(), "reply");

        // The mark is a jump stop (no OSC 133 prompts in this terminal).
        assert!(term.jump_to_anchor(-1, &[3]));
        assert_eq!(term.scrollbar().offset, 3);
        assert!(!term.jump_to_prompt(-1));

        // Alternate screen: primary-screen marks are not reported.
        term.vt_write(b"\x1b[?1049h");
        assert_eq!(term.mark_row(mark), None);
        assert_eq!(term.mark_row(end_mark), None);
        term.vt_write(b"\x1b[?1049l");
        assert_eq!(term.mark_row(mark), Some(3));
        assert_eq!(term.mark_row(end_mark), Some(5));

        assert_eq!(term.mark_count(), 2);
        term.release_mark(mark);
        term.release_mark(end_mark);
        assert_eq!(term.mark_count(), 0);
        assert_eq!(term.mark_row(mark), None);

        // A 7502 sequence must not be mistaken for 7501 (or vice versa).
        term.vt_write(b"\x1b]7502;state=working\x07\x1b]7501;t=begin:id=2\x07");
        assert!(term.take_events().is_empty());
    }

    #[test]
    fn osc_7502_end_mark_pins_at_stream_offset_before_trailing_output_and_alt_screen() {
        let mut term = Terminal::new(20, 6, 10, 20).expect("terminal init");

        // Single vt_write containing begin on row 1, reply line on row 2, end on row 2,
        // followed immediately by more lines and an alt-screen switch.
        let chunk = concat!(
            "hdr\r\n",
            "\x1b]7502;t=begin:id=7\x1b\\",
            "reply line 1\r\n",
            "reply line 2",
            "\x1b]7502;t=end:id=7\x1b\\",
            "\r\ntrailing 1\r\ntrailing 2\r\n",
            "\x1b[?1049h",
        );
        term.vt_write(chunk.as_bytes());
        let events: Vec<TurnMessage> = term
            .take_events()
            .into_iter()
            .filter_map(|e| match e {
                TerminalEvent::AgentTurn(m) => Some(m),
                _ => None,
            })
            .collect();
        let TurnMessage::Begin {
            mark: Some(begin_mark),
            ..
        } = events[0]
        else {
            panic!("expected begin mark, got {events:?}");
        };
        let TurnMessage::End {
            mark: Some(end_mark),
            ..
        } = events[1]
        else {
            panic!("expected end mark, got {events:?}");
        };
        // Currently on alt screen: primary-screen marks must not report.
        assert_eq!(term.mark_row(begin_mark), None);
        assert_eq!(term.mark_row(end_mark), None);
        // Back to primary screen: end_mark is on row 2, not row 5 (where trailing output landed).
        term.vt_write(b"\x1b[?1049l");
        assert_eq!(term.mark_row(begin_mark), Some(1));
        assert_eq!(term.mark_row(end_mark), Some(2));
        term.release_mark(begin_mark);
        term.release_mark(end_mark);
    }

    #[test]
    fn parses_osc_7501_program_status_and_probe_ordering() {
        let mut term = Terminal::new(40, 4, 10, 20).expect("terminal init");

        // Feature detection probe followed by DA1 (`CSI c`) must emit OSC 7501 reply before DA1.
        term.vt_write(b"\x1b]7501;?\x1b\\\x1b[c");
        let writes = term.take_pty_writes();
        assert!(
            writes.len() >= 2,
            "expected OSC 7501 + DA1 replies, got {writes:?}"
        );
        assert_eq!(writes[0], osc7501::PROBE_RESPONSE);
        assert!(writes[1].starts_with(b"\x1b[?"));

        let running_b64 = osc7501::encode_b64(b"running cargo test");
        let approve_b64 = osc7501::encode_b64(b"approve edit?");
        let title_b64 = osc7501::encode_b64(b"Edit file");

        // BEL-terminated sequence split across 3 chunks.
        term.vt_write(b"hello \x1b]75");
        term.vt_write(
            format!("01;state=working:progress=42:app=cargo:msg={running_b64}").as_bytes(),
        );
        term.vt_write(b"\x07 world");
        // ST-terminated blocked sequence with kind + title + hierarchical id.
        term.vt_write(
            format!(
                "\x1b]7501;state=blocked:kind=permission:id=agent/tool:title={title_b64}:msg={approve_b64}\x1b\\"
            )
            .as_bytes(),
        );
        // Clear sequence.
        term.vt_write(b"\x1b]7501;state=clear:id=agent\x07");

        let events: Vec<TerminalEvent> = term
            .take_events()
            .into_iter()
            .filter(|e| matches!(e, TerminalEvent::ProgramStatus(_)))
            .collect();
        assert_eq!(
            events,
            vec![
                TerminalEvent::ProgramStatus(ProgramStatusReport {
                    id: None,
                    state: ProgramStatusState::Working,
                    kind: None,
                    progress: Some(42),
                    app: Some("cargo".to_string()),
                    title: None,
                    message: Some("running cargo test".to_string()),
                }),
                TerminalEvent::ProgramStatus(ProgramStatusReport {
                    id: Some("agent/tool".to_string()),
                    state: ProgramStatusState::Blocked,
                    kind: Some(BlockedKind::Permission),
                    progress: None,
                    app: None,
                    title: Some("Edit file".to_string()),
                    message: Some("approve edit?".to_string()),
                }),
                TerminalEvent::ProgramStatus(ProgramStatusReport {
                    id: Some("agent".to_string()),
                    state: ProgramStatusState::Clear,
                    kind: None,
                    progress: None,
                    app: None,
                    title: None,
                    message: None,
                }),
            ]
        );
    }

    #[test]
    fn extracts_osc133_command_output_and_emits_command_finished_events() {
        let mut term = Terminal::new(24, 6, 10, 20).expect("terminal init");

        // Command 1 with wrapped user input across two rows, multi-line output, and OSC 133;D;0.
        term.vt_write(
            concat!(
                "\x1b]133;A\x07$ \x1b]133;B\x07echo first_command_that_wraps_line\r\n",
                "\x1b]133;C\x07out1 line a\r\n\r\nout1 line b\r\n",
                "\x1b]133;D;0\x07",
                // Command 2 with non-zero exit code.
                "\x1b]133;A\x07$ \x1b]133;B\x07false_cmd\r\n",
                "\x1b]133;C\x07err line 1\r\nerr line 2\r\n",
                "\x1b]133;D;2\x07",
                // Fresh idle prompt at the bottom.
                "\x1b]133;A\x07$ \x1b]133;B\x07"
            )
            .as_bytes(),
        );

        let finished: Vec<Option<i32>> = term
            .take_events()
            .into_iter()
            .filter_map(|e| match e {
                TerminalEvent::CommandFinished { exit_code } => Some(exit_code),
                _ => None,
            })
            .collect();
        assert_eq!(finished, vec![Some(0), Some(2)]);

        // `at_row: None` skips the idle bottom prompt and extracts command 2's output.
        let (sr2, er2, text2) = term
            .extract_command_output(None)
            .expect("last command output");
        assert_eq!(text2, "err line 1\nerr line 2");
        assert_eq!(er2, sr2 + 1);

        // Cursor on the bottom idle prompt also falls back to command 2's output.
        let sb = term.scrollbar();
        let (_, _, text_from_idle) = term
            .extract_command_output(Some(sb.total - 1))
            .expect("fallback from idle prompt");
        assert_eq!(text_from_idle, "err line 1\nerr line 2");

        // Cursor on command 1's prompt row (row 0) extracts command 1's output (excluding wrapped input).
        let (sr1, er1, text1) = term
            .extract_command_output(Some(0))
            .expect("first command output");
        assert_eq!(text1, "out1 line a\n\nout1 line b");
        assert!(sr1 >= 2 && er1 == sr1 + 2);

        // Cursor inside command 1's output also extracts command 1's full output block.
        let (_, _, text1_from_body) = term
            .extract_command_output(Some(sr1 + 1))
            .expect("first command output from body");
        assert_eq!(text1_from_body, "out1 line a\n\nout1 line b");

        // The list has both commands, newest first, without the idle prompt.
        let listed = term.command_outputs(10);
        let commands: Vec<(&str, &str)> = listed
            .iter()
            .map(|o| (o.command.as_str(), o.last_line.as_str()))
            .collect();
        assert_eq!(
            commands,
            vec![
                ("false_cmd", "err line 2"),
                ("echo first_command_that_wraps_line", "out1 line b"),
            ]
        );
        assert_eq!((listed[1].start_row, listed[1].end_row), (sr1, er1));
        assert_eq!(term.command_outputs(1), listed[..1]);
        assert_eq!(
            term.command_output_at_prompt(listed[1].prompt_row).as_ref(),
            Some(&listed[1])
        );
        assert_eq!(term.command_output_at_prompt(sr1), None, "not a prompt row");
    }

    #[test]
    fn tells_whether_something_is_typed_at_the_prompt() {
        let mut term = Terminal::new(20, 6, 10, 20).expect("terminal init");
        let mut typed_after = |bytes: &str| {
            term.vt_write(bytes.as_bytes());
            term.has_input_at_prompt()
        };
        assert!(!typed_after("text"), "no prompt");
        assert!(!typed_after("\r\n\x1b]133;A\x07~/src\r\n$ \x1b]133;B\x07"));
        assert!(
            !typed_after("\x1b7\x1b[15Gright\x1b8"),
            "a right prompt is not typed"
        );
        assert!(typed_after("rm -rf "));
        assert!(typed_after("\x1b[7D"), "moved to the start of the line");
        assert!(typed_after("\x1b[7Crun\r\n"), "wrapped or multi-line");
        assert!(!typed_after(
            "\x1b]133;C\x07out\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07"
        ));
    }

    #[test]
    fn lists_the_prompt_line_of_a_shell_that_does_not_mark_its_input() {
        let mut term = Terminal::new(40, 6, 10, 20).expect("terminal init");
        term.vt_write(
            b"\x1b]133;A\x07$ make all\r\n\x1b]133;C\x07built\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ",
        );
        let listed = term.command_outputs(10);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].command, "$ make all");
    }

    #[test]
    fn handles_osc0_osc2_osc4_osc10_12_osc104_110_112_osc9_9_and_osc1337() {
        let mut term = Terminal::new(40, 4, 10, 20).expect("terminal init");
        let base = term.snapshot_frame();

        // OSC 0 and OSC 2 window title updates.
        term.vt_write(b"\x1b]0;title-zero\x07");
        assert_eq!(term.take_title_if_changed().as_deref(), Some("title-zero"));
        term.vt_write(b"\x1b]2;title-two\x1b\\");
        assert_eq!(term.take_title_if_changed().as_deref(), Some("title-two"));

        // OSC 4 palette override, query, and OSC 104 reset.
        term.vt_write(b"\x1b]4;1;rgb:12/34/56\x07\x1b[31mR\x1b[0m");
        let after_osc4 = term.snapshot_frame();
        assert_eq!(
            after_osc4.cell(0, 0).unwrap().fg,
            Rgb::new(0x12, 0x34, 0x56)
        );
        term.vt_write(b"\x1b]4;1;?\x07");
        let osc4_reply: Vec<u8> = term.take_pty_writes().into_iter().flatten().collect();
        assert!(
            osc4_reply
                .windows(b"4;1;rgb:".len())
                .any(|w| w == b"4;1;rgb:"),
            "expected OSC 4 query reply, got {:?}",
            String::from_utf8_lossy(&osc4_reply)
        );
        term.vt_write(b"\x1b]104;1\x07");
        let after_osc104 = term.snapshot_frame();
        assert_eq!(
            after_osc104.cell(0, 0).unwrap().fg,
            Theme::kanagawa().ansi_16[1]
        );

        // OSC 10/11/12 fg/bg/cursor overrides and OSC 110/111/112 resets.
        term.vt_write(b"\x1b]10;#112233\x07\x1b]11;#445566\x07\x1b]12;#778899\x07");
        let after_dyn = term.snapshot_frame();
        assert_eq!(after_dyn.default_fg, Rgb::new(0x11, 0x22, 0x33));
        assert_eq!(after_dyn.default_bg, Rgb::new(0x44, 0x55, 0x66));
        assert_eq!(after_dyn.cursor.unwrap().color, Rgb::new(0x77, 0x88, 0x99));
        term.vt_write(b"\x1b]110\x07\x1b]111\x07\x1b]112\x07");
        let after_reset = term.snapshot_frame();
        assert_eq!(after_reset.default_fg, base.default_fg);
        assert_eq!(after_reset.default_bg, base.default_bg);
        assert_eq!(
            after_reset.cursor.unwrap().color,
            base.cursor.unwrap().color
        );

        // OSC 9;9 ConEmu pwd + OSC 1337 CurrentDir & Copy.
        term.vt_write(b"\x1b]9;9;/var/tmp\x07");
        assert_eq!(term.pwd().as_deref(), Some("/var/tmp"));
        term.vt_write(b"\x1b]1337;CurrentDir=/etc\x07");
        assert_eq!(term.pwd().as_deref(), Some("/etc"));
        term.vt_write(b"\x1b]1337;Copy=:aXRlcm0yLWNvcHk=\x07");
        let events = term.take_events();
        assert!(events.contains(&TerminalEvent::ClipboardWrite {
            location: ClipboardLocation::Standard,
            text: "iterm2-copy".to_string(),
        }));
    }

    #[test]
    fn osc_7502_marks_are_capped_and_ris_emits_terminal_reset() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");

        // Even without OSC 7501, OSC 7502 marks are created and capped at MAX_TRACKED_MARKS.
        let mut flood = Vec::new();
        for i in 0..MAX_TRACKED_MARKS + 100 {
            flood.extend_from_slice(format!("\x1b]7502;t=begin:id={i}\x07").as_bytes());
        }
        term.vt_write(&flood);
        assert_eq!(term.mark_count(), MAX_TRACKED_MARKS);
        for e in term.take_events() {
            if let TerminalEvent::AgentTurn(TurnMessage::Begin { mark: Some(m), .. }) = e {
                term.release_mark(m);
            }
        }
        assert_eq!(term.mark_count(), 0);

        // RIS (ESC c) emits TerminalReset so consumers abort any unfinished turn.
        term.vt_write(b"\x1b]7502;t=begin:id=open\x07hello\x1bc");
        let events = term.take_events();
        assert!(events.contains(&TerminalEvent::TerminalReset));
        for e in events {
            if let TerminalEvent::AgentTurn(TurnMessage::Begin { mark: Some(m), .. }) = e {
                term.release_mark(m);
            }
        }
    }

    #[test]
    fn capture_plain_lines_preserves_dirty_state_and_alt_screen_skips_7502_marks() {
        let mut term = Terminal::new(20, 4, 10, 20).expect("terminal init");
        term.vt_write(b"hello world");
        assert_eq!(term.capture_plain_lines(None), "hello world");
        // Capturing viewport must not clear render_state dirty flags.
        let snap = term
            .snapshot_dirty(false)
            .expect("dirty frame must survive capture_plain_lines");
        assert!(!snap.dirty_rows.is_empty());

        // Frame::cell rejects out-of-bounds col rather than wrapping into the next row.
        let frame = term.snapshot_frame();
        assert!(frame.cell(0, 20).is_none());

        // Alternate screen must not allocate OSC 7502 marks.
        term.vt_write(b"\x1b[?1049h\x1b]7502;t=begin:id=alt\x07\x1b]7502;t=end:id=alt\x07");
        assert_eq!(term.mark_count(), 0);
    }

    #[test]
    fn utf8_curly_quotes_do_not_trigger_8bit_osc_controls() {
        let mut term = Terminal::new(40, 4, 10, 20).expect("terminal init");
        // `”` is E2 80 9D and `“` is E2 80 9C: neither may be parsed as 8-bit OSC/ST.
        term.vt_write("say ”133;D;0“ ok".as_bytes());
        assert!(term.take_events().is_empty());

        // Real OSC 133;D containing a curly quote preserves its exit code.
        term.vt_write("\x1b]133;D;7;note=“quoted”\x07".as_bytes());
        assert_eq!(
            term.take_events(),
            vec![TerminalEvent::CommandFinished { exit_code: Some(7) }]
        );
    }
}
