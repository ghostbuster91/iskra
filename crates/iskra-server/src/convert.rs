//! Conversions between `iskra-vt` types and `iskra-proto` wire types.

use iskra_proto::rows_blob::RowBlobWriter;
use iskra_proto::{
    PaneId, WireAgentState, WireBlockedKind, WireCell, WireCellWidth, WireCursor, WireCursorStyle,
    WireFrameUpdate, WireKeyAction, WireKeyEvent, WireMouseAction, WireMouseButton, WireMouseEvent,
    WirePlacement, WireProgressState, WireRgb, WireScrollbar, WireSearchMatch, WireSelectionMode,
    WireTheme,
};
use iskra_vt::{
    BlockedKind, CELL_FLAG_HAS_EXPLICIT_BG, CELL_FLAG_HAS_LINE_COLOR, Cell, CellWidth, CursorState,
    CursorStyle, DirtyFrame, ExtractMode, Key, KeyAction, KeyInput, Mods, MouseAction, MouseButton,
    MouseInput, ProgramStatusState, ProgressState, Rgb, Scrollbar, SearchMatch, Theme,
};

pub fn rgb_to_wire(c: Rgb) -> WireRgb {
    WireRgb {
        r: c.r,
        g: c.g,
        b: c.b,
    }
}

pub fn wire_rgb_to_vt(c: WireRgb) -> Rgb {
    Rgb::new(c.r, c.g, c.b)
}

pub fn wire_theme_to_vt(t: &WireTheme) -> Theme {
    Theme {
        foreground: wire_rgb_to_vt(t.foreground),
        background: wire_rgb_to_vt(t.background),
        cursor: wire_rgb_to_vt(t.cursor),
        ansi_16: t.ansi_16.map(wire_rgb_to_vt),
    }
}

pub fn cursor_to_wire(c: CursorState) -> WireCursor {
    WireCursor {
        x: c.x,
        y: c.y,
        visible: c.visible,
        style: match c.style {
            CursorStyle::Bar => WireCursorStyle::Bar,
            CursorStyle::Block => WireCursorStyle::Block,
            CursorStyle::Underline => WireCursorStyle::Underline,
            CursorStyle::BlockHollow => WireCursorStyle::BlockHollow,
        },
        color: rgb_to_wire(c.color),
    }
}

#[inline]
fn cell_flags(c: &Cell) -> u16 {
    c.wire_flags()
}

pub fn cell_to_wire(c: &Cell) -> WireCell {
    let flags = cell_flags(c);
    let bg = c.has_explicit_bg().then(|| rgb_to_wire(c.bg));
    WireCell {
        text: c.text.as_str().to_owned(),
        fg: rgb_to_wire(c.fg),
        bg,
        flags,
        width: match c.width() {
            CellWidth::Narrow => WireCellWidth::Narrow,
            CellWidth::Wide => WireCellWidth::Wide,
            CellWidth::SpacerTail => WireCellWidth::SpacerTail,
            CellWidth::SpacerHead => WireCellWidth::SpacerHead,
        },
    }
}

#[inline]
fn is_plain_blank(c: &Cell) -> bool {
    let b = c.text.as_bytes();
    (b.is_empty() || b == b" ") && (c.flags & !CELL_FLAG_HAS_EXPLICIT_BG) == 0
}

pub fn progress_state_to_wire(s: ProgressState) -> WireProgressState {
    match s {
        ProgressState::Remove => WireProgressState::Remove,
        ProgressState::Set => WireProgressState::Set,
        ProgressState::Error => WireProgressState::Error,
        ProgressState::Indeterminate => WireProgressState::Indeterminate,
        ProgressState::Pause => WireProgressState::Pause,
    }
}

pub fn program_status_state_to_wire(s: ProgramStatusState) -> Option<WireAgentState> {
    match s {
        ProgramStatusState::Idle => Some(WireAgentState::Idle),
        ProgramStatusState::Working => Some(WireAgentState::Working),
        ProgramStatusState::Blocked => Some(WireAgentState::Waiting),
        ProgramStatusState::Done => Some(WireAgentState::Done),
        ProgramStatusState::Error => Some(WireAgentState::Error),
        ProgramStatusState::Clear => None,
    }
}

pub fn blocked_kind_to_wire(k: BlockedKind) -> WireBlockedKind {
    match k {
        BlockedKind::Permission => WireBlockedKind::Permission,
        BlockedKind::Question => WireBlockedKind::Question,
        BlockedKind::Auth => WireBlockedKind::Auth,
    }
}

/// Maximum run of consecutive plain spaces between two matching styled glyphs to fold inline into
/// a `Span` rather than splitting into `Span + Blank + Span`.
const MAX_INLINE_SPACE_RUN: u16 = 8;

#[inline]
fn cell_width_to_wire(w: CellWidth) -> WireCellWidth {
    match w {
        CellWidth::Narrow => WireCellWidth::Narrow,
        CellWidth::Wide => WireCellWidth::Wide,
        CellWidth::SpacerTail => WireCellWidth::SpacerTail,
        CellWidth::SpacerHead => WireCellWidth::SpacerHead,
    }
}

#[inline]
fn is_single_scalar_bytes(bytes: &[u8]) -> bool {
    match bytes.len() {
        1 => bytes[0] < 0x80,
        2 => (bytes[0] & 0xE0) == 0xC0,
        3 => (bytes[0] & 0xF0) == 0xE0,
        4 => (bytes[0] & 0xF8) == 0xF0,
        _ => false,
    }
}

fn encode_row_into_blob(row: &[Cell], writer: &mut RowBlobWriter<'_>, span_buf: &mut Vec<u8>) {
    // Active pending run held in stack locals so the row encodes in one pass with zero allocations.
    let mut blank_count: u16 = 0;
    let mut blank_bg: Option<WireRgb> = None;

    let mut span_active = false;
    let mut span_ascii = true;
    let mut span_fg = WireRgb { r: 0, g: 0, b: 0 };
    let mut span_bg: Option<WireRgb> = None;
    let mut span_flags: u16 = 0;
    span_buf.clear();

    // Consecutive plain spaces following an active span, flushed either into the span (if bridged
    // by a matching styled cell within `MAX_INLINE_SPACE_RUN`) or as a `Blank` run.
    let mut pending_spaces: u16 = 0;
    let mut pending_space_bg: Option<WireRgb> = None;

    let flush_blank = |writer: &mut RowBlobWriter<'_>, count: &mut u16, bg: Option<WireRgb>| {
        if *count > 0 {
            writer.write_blank(*count, bg);
            *count = 0;
        }
    };

    let flush_span = |writer: &mut RowBlobWriter<'_>,
                      active: &mut bool,
                      ascii: &mut bool,
                      fg: WireRgb,
                      bg: Option<WireRgb>,
                      flags: u16,
                      buf: &mut Vec<u8>| {
        if *active {
            if *ascii && buf.len() == 1 {
                writer.write_single_ascii(buf[0], fg, bg, flags);
            } else {
                writer.write_span(buf, *ascii, fg, bg, flags);
            }
            buf.clear();
            *active = false;
            *ascii = true;
        }
    };

    let mut line = None;
    for c in row {
        if c.flags & CELL_FLAG_HAS_LINE_COLOR != 0 && line != Some(c.line) {
            flush_span(
                writer,
                &mut span_active,
                &mut span_ascii,
                span_fg,
                span_bg,
                span_flags,
                span_buf,
            );
            writer.write_line_color(rgb_to_wire(c.line));
            line = Some(c.line);
        }
        let bytes = c.text.as_bytes();
        if is_plain_blank(c) {
            let bg = c.has_explicit_bg().then(|| rgb_to_wire(c.bg));
            if span_active
                && bytes == b" "
                && span_bg == bg
                && (span_flags & !CELL_FLAG_HAS_EXPLICIT_BG) == 0
            {
                if pending_spaces < MAX_INLINE_SPACE_RUN {
                    pending_spaces += 1;
                    pending_space_bg = bg;
                    continue;
                }
                // Exceeded inline space cap: close span and convert spaces into Blank run.
                flush_span(
                    writer,
                    &mut span_active,
                    &mut span_ascii,
                    span_fg,
                    span_bg,
                    span_flags,
                    span_buf,
                );
                blank_count = pending_spaces + 1;
                blank_bg = pending_space_bg;
                pending_spaces = 0;
                continue;
            }
            if span_active {
                flush_span(
                    writer,
                    &mut span_active,
                    &mut span_ascii,
                    span_fg,
                    span_bg,
                    span_flags,
                    span_buf,
                );
            }
            if pending_spaces > 0 {
                if blank_count > 0 && blank_bg == pending_space_bg {
                    blank_count = blank_count.saturating_add(pending_spaces);
                } else {
                    flush_blank(writer, &mut blank_count, blank_bg);
                    blank_count = pending_spaces;
                    blank_bg = pending_space_bg;
                }
                pending_spaces = 0;
            }
            if blank_count > 0 && blank_bg == bg && blank_count < u16::MAX {
                blank_count += 1;
            } else {
                flush_blank(writer, &mut blank_count, blank_bg);
                blank_count = 1;
                blank_bg = bg;
            }
            continue;
        }

        if c.width() == CellWidth::Narrow && is_single_scalar_bytes(bytes) {
            let fg = rgb_to_wire(c.fg);
            let bg = c.has_explicit_bg().then(|| rgb_to_wire(c.bg));
            let flags = cell_flags(c);
            let cell_ascii = bytes.len() == 1;

            if span_active && span_fg == fg && span_bg == bg && span_flags == flags {
                if pending_spaces > 0 {
                    span_buf.resize(span_buf.len() + pending_spaces as usize, b' ');
                    pending_spaces = 0;
                }
                span_ascii &= cell_ascii;
                span_buf.extend_from_slice(bytes);
                continue;
            }

            if span_active {
                flush_span(
                    writer,
                    &mut span_active,
                    &mut span_ascii,
                    span_fg,
                    span_bg,
                    span_flags,
                    span_buf,
                );
            }
            if pending_spaces > 0 {
                flush_blank(writer, &mut blank_count, blank_bg);
                writer.write_blank(pending_spaces, pending_space_bg);
                pending_spaces = 0;
            } else {
                flush_blank(writer, &mut blank_count, blank_bg);
            }

            span_active = true;
            span_ascii = cell_ascii;
            span_fg = fg;
            span_bg = bg;
            span_flags = flags;
            span_buf.extend_from_slice(bytes);
            continue;
        }

        if span_active {
            flush_span(
                writer,
                &mut span_active,
                &mut span_ascii,
                span_fg,
                span_bg,
                span_flags,
                span_buf,
            );
        }
        if pending_spaces > 0 {
            flush_blank(writer, &mut blank_count, blank_bg);
            writer.write_blank(pending_spaces, pending_space_bg);
            pending_spaces = 0;
        } else {
            flush_blank(writer, &mut blank_count, blank_bg);
        }
        writer.write_cell(
            c.text.as_str(),
            rgb_to_wire(c.fg),
            c.has_explicit_bg().then(|| rgb_to_wire(c.bg)),
            cell_flags(c),
            cell_width_to_wire(c.width()),
        );
    }

    if span_active {
        flush_span(
            writer,
            &mut span_active,
            &mut span_ascii,
            span_fg,
            span_bg,
            span_flags,
            span_buf,
        );
    }
    if pending_spaces > 0 {
        flush_blank(writer, &mut blank_count, blank_bg);
        writer.write_blank(pending_spaces, pending_space_bg);
    } else {
        flush_blank(writer, &mut blank_count, blank_bg);
    }
}

pub fn scrollbar_to_wire(sb: Scrollbar) -> WireScrollbar {
    WireScrollbar {
        total: sb.total,
        offset: sb.offset,
        len: sb.len,
    }
}

pub fn search_match_to_wire(m: SearchMatch) -> WireSearchMatch {
    WireSearchMatch {
        row: m.row,
        start_col: m.start_col,
        end_col: m.end_col,
    }
}

pub fn wire_selection_mode_to_extract(mode: WireSelectionMode) -> ExtractMode {
    match mode {
        WireSelectionMode::Char => ExtractMode::Char,
        WireSelectionMode::Line => ExtractMode::Line,
        WireSelectionMode::Block => ExtractMode::Block,
    }
}

/// `command_times` is left as unchanged, for the caller to fill in.
pub fn dirty_frame_to_wire(
    pane: PaneId,
    dirty: &DirtyFrame,
    scrollbar: Scrollbar,
    kitty_flags: u8,
    mouse_tracking: bool,
    title: Option<String>,
    placements: Option<Vec<WirePlacement>>,
) -> WireFrameUpdate {
    let mut rows_blob = Vec::with_capacity(dirty.dirty_rows.len() * 192);
    let mut span_buf = Vec::with_capacity(256);
    {
        let mut writer = RowBlobWriter::new(&mut rows_blob);
        for (y, row) in &dirty.dirty_rows {
            writer.begin_row(*y);
            encode_row_into_blob(row, &mut writer, &mut span_buf);
            writer.end_row();
        }
    }
    WireFrameUpdate {
        seq: 0,
        pane,
        cols: dirty.cols,
        rows: dirty.rows,
        default_fg: rgb_to_wire(dirty.default_fg),
        default_bg: rgb_to_wire(dirty.default_bg),
        cursor: dirty.cursor.map(cursor_to_wire),
        scrollbar: scrollbar_to_wire(scrollbar),
        kitty_flags,
        mouse_tracking,
        title,
        full: dirty.full,
        row_copies: dirty.row_copies.clone(),
        dirty_row_count: dirty.dirty_rows.len() as u16,
        rows_blob,
        placements,
        command_times: None,
        rows_moved: 0,
    }
}

pub fn wire_to_key_input(ev: &WireKeyEvent) -> KeyInput<'_> {
    KeyInput {
        action: match ev.action {
            WireKeyAction::Release => KeyAction::Release,
            WireKeyAction::Press => KeyAction::Press,
            WireKeyAction::Repeat => KeyAction::Repeat,
        },
        key: Key::from_i32(ev.key),
        mods: Mods(ev.mods),
        consumed_mods: Mods(ev.consumed_mods),
        composing: ev.composing,
        utf8: ev.utf8.as_deref(),
        unshifted_codepoint: ev.unshifted_codepoint,
    }
}

pub fn wire_to_mouse_input(ev: &WireMouseEvent) -> MouseInput {
    MouseInput {
        action: match ev.action {
            WireMouseAction::Press => MouseAction::Press,
            WireMouseAction::Release => MouseAction::Release,
            WireMouseAction::Motion => MouseAction::Motion,
        },
        button: ev.button.map(|b| match b {
            WireMouseButton::Left => MouseButton::Left,
            WireMouseButton::Right => MouseButton::Right,
            WireMouseButton::Middle => MouseButton::Middle,
            WireMouseButton::WheelUp => MouseButton::WheelUp,
            WireMouseButton::WheelDown => MouseButton::WheelDown,
            WireMouseButton::WheelLeft => MouseButton::WheelLeft,
            WireMouseButton::WheelRight => MouseButton::WheelRight,
        }),
        mods: Mods(ev.mods),
        x_px: ev.x_px,
        y_px: ev.y_px,
        any_button_pressed: ev.any_button_pressed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::rows_blob::{BorrowedRun, RowBlobIter};
    use iskra_vt::CellText;

    fn styled_cell(ch: char, fg: Rgb, bg: Option<Rgb>) -> Cell {
        let mut c = Cell::blank(fg, bg.unwrap_or(Rgb::new(0, 0, 0)), bg.is_some());
        c.text = CellText::from_char(ch);
        c
    }

    fn encode_single_row(row: &[Cell]) -> Vec<u8> {
        let mut blob = Vec::new();
        let mut span = Vec::new();
        let mut w = RowBlobWriter::new(&mut blob);
        w.begin_row(0);
        encode_row_into_blob(row, &mut w, &mut span);
        w.end_row();
        blob
    }

    #[test]
    fn unique_styled_cells_emit_zero_alloc_char_runs() {
        let row = vec![
            styled_cell('A', Rgb::new(1, 2, 3), Some(Rgb::new(10, 20, 30))),
            styled_cell('B', Rgb::new(4, 5, 6), Some(Rgb::new(11, 21, 31))),
            styled_cell('C', Rgb::new(7, 8, 9), None),
        ];
        let blob = encode_single_row(&row);
        let (_, runs_iter) = RowBlobIter::new(&blob).next().unwrap();
        let runs: Vec<BorrowedRun<'_>> = runs_iter.collect();
        assert_eq!(runs.len(), 3);
        assert!(matches!(
            runs[0],
            BorrowedRun::SingleAscii { byte: b'A', .. }
        ));
        assert!(matches!(
            runs[1],
            BorrowedRun::SingleAscii { byte: b'B', .. }
        ));
        assert!(matches!(
            runs[2],
            BorrowedRun::SingleAscii { byte: b'C', .. }
        ));
    }

    #[test]
    fn adjacent_same_style_char_promotes_to_span_including_spaces() {
        let fg = Rgb::new(200, 200, 200);
        let row = vec![
            styled_cell('h', fg, None),
            styled_cell('i', fg, None),
            styled_cell(' ', fg, None),
            styled_cell('!', fg, None),
            styled_cell('X', Rgb::new(255, 0, 0), None),
        ];
        let blob = encode_single_row(&row);
        let (_, runs_iter) = RowBlobIter::new(&blob).next().unwrap();
        let runs: Vec<BorrowedRun<'_>> = runs_iter.collect();
        assert_eq!(runs.len(), 2);
        match runs[0] {
            BorrowedRun::AsciiSpan { bytes, .. } => assert_eq!(bytes, b"hi !"),
            other => panic!("expected promoted AsciiSpan, got {other:?}"),
        }
        assert!(matches!(
            runs[1],
            BorrowedRun::SingleAscii { byte: b'X', .. }
        ));
    }
}
