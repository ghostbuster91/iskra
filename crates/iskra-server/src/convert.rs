//! Conversions between `iskra-vt` types and `iskra-proto` wire types.

use iskra_proto::{
    PaneId, WireCell, WireCellRun, WireCellWidth, WireCursor, WireCursorStyle, WireFrameUpdate,
    WireKeyAction, WireKeyEvent, WireMouseAction, WireMouseButton, WireMouseEvent,
    WireProgressState, WireRgb, WireUnderline, pack_cell_flags,
};
use iskra_vt::{
    Cell, CellWidth, CursorState, CursorStyle, DirtyFrame, Key, KeyAction, KeyInput, Mods,
    MouseAction, MouseButton, MouseInput, ProgressState, Rgb, UnderlineStyle,
};

pub fn rgb_to_wire(c: Rgb) -> WireRgb {
    WireRgb {
        r: c.r,
        g: c.g,
        b: c.b,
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

pub fn cell_to_wire(c: Cell) -> WireCell {
    let flags = cell_flags(&c);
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
fn is_single_scalar(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some() && chars.next().is_none()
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

fn encode_row_runs(row: Vec<Cell>) -> Vec<WireCellRun> {
    let mut out = Vec::with_capacity(row.len() / 8 + 4);
    for c in row {
        // Merge a single space directly into an active matching style span so prose/code runs
        // stay contiguous instead of fragmenting at every word boundary.
        if c.text == " "
            && c.width == CellWidth::Narrow
            && let Some(WireCellRun::Span {
                text,
                fg,
                bg,
                flags,
            }) = out.last_mut()
            && *fg == rgb_to_wire(c.fg)
            && *bg == c.has_explicit_bg.then(|| rgb_to_wire(c.bg))
            && *flags == cell_flags(&c)
        {
            text.push(' ');
            continue;
        }

        if is_plain_blank(&c) {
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

        if c.width == CellWidth::Narrow && is_single_scalar(c.text.as_str()) {
            let fg = rgb_to_wire(c.fg);
            let bg = c.has_explicit_bg.then(|| rgb_to_wire(c.bg));
            let flags = cell_flags(&c);
            if let Some(WireCellRun::Span {
                text,
                fg: prev_fg,
                bg: prev_bg,
                flags: prev_flags,
            }) = out.last_mut()
                && *prev_fg == fg
                && *prev_bg == bg
                && *prev_flags == flags
            {
                text.push_str(c.text.as_str());
                continue;
            }
            let mut text = String::with_capacity(16);
            text.push_str(c.text.as_str());
            out.push(WireCellRun::Span {
                text,
                fg,
                bg,
                flags,
            });
            continue;
        }

        out.push(WireCellRun::Cell(cell_to_wire(c)));
    }
    out
}

pub fn dirty_frame_to_wire(
    pane: PaneId,
    dirty: DirtyFrame,
    kitty_flags: u8,
    mouse_tracking: bool,
    title: Option<String>,
) -> WireFrameUpdate {
    WireFrameUpdate {
        seq: 0,
        pane,
        cols: dirty.cols,
        rows: dirty.rows,
        default_fg: rgb_to_wire(dirty.default_fg),
        default_bg: rgb_to_wire(dirty.default_bg),
        cursor: dirty.cursor.map(cursor_to_wire),
        kitty_flags,
        mouse_tracking,
        title,
        full: dirty.full,
        dirty_rows: dirty
            .dirty_rows
            .into_iter()
            .map(|(y, row)| (y, encode_row_runs(row)))
            .collect(),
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
