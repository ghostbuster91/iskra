//! Conversions between `iskra-vt` types and `iskra-proto` wire types.

use iskra_proto::{
    PaneId, WireAgentState, WireBlockedKind, WireCell, WireCellRun, WireCellWidth, WireCursor,
    WireCursorStyle, WireFrameUpdate, WireKeyAction, WireKeyEvent, WireMouseAction,
    WireMouseButton, WireMouseEvent, WirePlacement, WireProgressState, WireRgb, WireScrollbar,
    WireSearchMatch, WireSelectionMode, WireTheme, WireUnderline, pack_cell_flags,
};
use iskra_vt::{
    BlockedKind, Cell, CellWidth, CursorState, CursorStyle, DirtyFrame, ExtractMode, Key,
    KeyAction, KeyInput, Mods, MouseAction, MouseButton, MouseInput, ProgramStatusState,
    ProgressState, Rgb, Scrollbar, SearchMatch, Theme, UnderlineStyle,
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

fn underline_to_wire(u: UnderlineStyle) -> WireUnderline {
    match u {
        UnderlineStyle::None => WireUnderline::None,
        UnderlineStyle::Single => WireUnderline::Single,
        UnderlineStyle::Double => WireUnderline::Double,
        UnderlineStyle::Curly => WireUnderline::Curly,
        UnderlineStyle::Dotted => WireUnderline::Dotted,
        UnderlineStyle::Dashed => WireUnderline::Dashed,
    }
}

#[inline]
fn cell_flags(c: &Cell) -> u16 {
    pack_cell_flags(
        c.has_explicit_bg,
        c.bold,
        c.italic,
        c.faint,
        c.invisible,
        c.strikethrough,
        c.has_hyperlink,
        underline_to_wire(c.underline),
    )
}

pub fn cell_to_wire(c: &Cell) -> WireCell {
    let flags = cell_flags(c);
    let bg = c.has_explicit_bg.then(|| rgb_to_wire(c.bg));
    WireCell {
        text: c.text.as_str().to_owned(),
        fg: rgb_to_wire(c.fg),
        bg,
        flags,
        width: match c.width {
            CellWidth::Narrow => WireCellWidth::Narrow,
            CellWidth::Wide => WireCellWidth::Wide,
            CellWidth::SpacerTail => WireCellWidth::SpacerTail,
            CellWidth::SpacerHead => WireCellWidth::SpacerHead,
        },
    }
}

#[inline]
fn is_plain_blank(c: &Cell) -> bool {
    (c.text.is_empty() || c.text == " ")
        && !c.bold
        && !c.italic
        && !c.faint
        && !c.invisible
        && !c.strikethrough
        && !c.has_hyperlink
        && c.underline == UnderlineStyle::None
        && c.width == CellWidth::Narrow
}

#[inline]
fn single_scalar(s: &str) -> Option<char> {
    let bytes = s.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii() {
        return Some(bytes[0] as char);
    }
    let mut chars = s.chars();
    let ch = chars.next()?;
    chars.next().is_none().then_some(ch)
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

fn push_styled_char(
    out: &mut Vec<WireCellRun>,
    ch: char,
    fg: WireRgb,
    bg: Option<WireRgb>,
    flags: u16,
) {
    match out.last_mut() {
        Some(WireCellRun::Span {
            text,
            fg: prev_fg,
            bg: prev_bg,
            flags: prev_flags,
        }) if *prev_fg == fg && *prev_bg == bg && *prev_flags == flags => {
            text.push(ch);
        }
        Some(last @ WireCellRun::Char { .. }) => {
            if let WireCellRun::Char {
                ch: prev_ch,
                fg: prev_fg,
                bg: prev_bg,
                flags: prev_flags,
            } = *last
                && prev_fg == fg
                && prev_bg == bg
                && prev_flags == flags
            {
                let mut text = String::with_capacity(16);
                text.push(prev_ch);
                text.push(ch);
                *last = WireCellRun::Span {
                    text,
                    fg,
                    bg,
                    flags,
                };
                return;
            }
            out.push(WireCellRun::Char { ch, fg, bg, flags });
        }
        _ => {
            out.push(WireCellRun::Char { ch, fg, bg, flags });
        }
    }
}

fn encode_row_runs(row: &[Cell]) -> Vec<WireCellRun> {
    let mut out = Vec::with_capacity(row.len() / 8 + 4);
    for c in row {
        // Merge a single space directly into an active matching style run so prose/code runs
        // stay contiguous instead of fragmenting at every word boundary.
        if c.text == " " && c.width == CellWidth::Narrow {
            let fg = rgb_to_wire(c.fg);
            let bg = c.has_explicit_bg.then(|| rgb_to_wire(c.bg));
            let flags = cell_flags(c);
            let matches_prev = match out.last() {
                Some(WireCellRun::Span {
                    fg: prev_fg,
                    bg: prev_bg,
                    flags: prev_flags,
                    ..
                })
                | Some(WireCellRun::Char {
                    fg: prev_fg,
                    bg: prev_bg,
                    flags: prev_flags,
                    ..
                }) => *prev_fg == fg && *prev_bg == bg && *prev_flags == flags,
                _ => false,
            };
            if matches_prev {
                push_styled_char(&mut out, ' ', fg, bg, flags);
                continue;
            }
        }

        if is_plain_blank(c) {
            let bg = c.has_explicit_bg.then(|| rgb_to_wire(c.bg));
            if let Some(WireCellRun::Blank { count, bg: prev_bg }) = out.last_mut()
                && *prev_bg == bg
                && *count < u16::MAX
            {
                *count += 1;
                continue;
            }
            out.push(WireCellRun::Blank { count: 1, bg });
            continue;
        }

        if c.width == CellWidth::Narrow
            && let Some(ch) = single_scalar(c.text.as_str())
        {
            let fg = rgb_to_wire(c.fg);
            let bg = c.has_explicit_bg.then(|| rgb_to_wire(c.bg));
            let flags = cell_flags(c);
            push_styled_char(&mut out, ch, fg, bg, flags);
            continue;
        }

        out.push(WireCellRun::Cell(cell_to_wire(c)));
    }
    out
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

pub fn dirty_frame_to_wire(
    pane: PaneId,
    dirty: &DirtyFrame,
    scrollbar: Scrollbar,
    kitty_flags: u8,
    mouse_tracking: bool,
    title: Option<String>,
    placements: Option<Vec<WirePlacement>>,
) -> WireFrameUpdate {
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
        dirty_rows: dirty
            .dirty_rows
            .iter()
            .map(|(y, row)| (*y, encode_row_runs(row)))
            .collect(),
        placements,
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
    use iskra_vt::CellText;

    fn styled_cell(ch: char, fg: Rgb, bg: Option<Rgb>) -> Cell {
        let mut c = Cell::blank(fg, bg.unwrap_or(Rgb::new(0, 0, 0)), bg.is_some());
        c.text = CellText::from_char(ch);
        c
    }

    #[test]
    fn unique_styled_cells_emit_zero_alloc_char_runs() {
        let row = vec![
            styled_cell('A', Rgb::new(1, 2, 3), Some(Rgb::new(10, 20, 30))),
            styled_cell('B', Rgb::new(4, 5, 6), Some(Rgb::new(11, 21, 31))),
            styled_cell('C', Rgb::new(7, 8, 9), None),
        ];
        let runs = encode_row_runs(&row);
        assert_eq!(runs.len(), 3);
        assert!(matches!(runs[0], WireCellRun::Char { ch: 'A', .. }));
        assert!(matches!(runs[1], WireCellRun::Char { ch: 'B', .. }));
        assert!(matches!(runs[2], WireCellRun::Char { ch: 'C', .. }));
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
        let runs = encode_row_runs(&row);
        assert_eq!(runs.len(), 2);
        match &runs[0] {
            WireCellRun::Span { text, .. } => assert_eq!(text, "hi !"),
            other => panic!("expected promoted Span, got {other:?}"),
        }
        assert!(matches!(runs[1], WireCellRun::Char { ch: 'X', .. }));
    }
}
