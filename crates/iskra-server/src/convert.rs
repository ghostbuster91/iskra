//! Conversions between `iskra-vt` types and `iskra-proto` wire types.

use iskra_proto::{
    PaneId, WireCell, WireCellWidth, WireCursor, WireCursorStyle, WireFrameUpdate, WireKeyAction,
    WireKeyEvent, WireMouseAction, WireMouseButton, WireMouseEvent, WireRgb, WireUnderline,
};
use iskra_vt::{
    Cell, CellWidth, CursorState, CursorStyle, DirtyFrame, Key, KeyAction, KeyInput, Mods,
    MouseAction, MouseButton, MouseInput, Rgb, UnderlineStyle,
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

pub fn cell_to_wire(c: Cell) -> WireCell {
    WireCell {
        text: c.text,
        fg: rgb_to_wire(c.fg),
        bg: rgb_to_wire(c.bg),
        has_explicit_bg: c.has_explicit_bg,
        bold: c.bold,
        italic: c.italic,
        faint: c.faint,
        invisible: c.invisible,
        strikethrough: c.strikethrough,
        underline: match c.underline {
            UnderlineStyle::None => WireUnderline::None,
            UnderlineStyle::Single => WireUnderline::Single,
            UnderlineStyle::Double => WireUnderline::Double,
            UnderlineStyle::Curly => WireUnderline::Curly,
            UnderlineStyle::Dotted => WireUnderline::Dotted,
            UnderlineStyle::Dashed => WireUnderline::Dashed,
        },
        width: match c.width {
            CellWidth::Narrow => WireCellWidth::Narrow,
            CellWidth::Wide => WireCellWidth::Wide,
            CellWidth::SpacerTail => WireCellWidth::SpacerTail,
            CellWidth::SpacerHead => WireCellWidth::SpacerHead,
        },
    }
}

pub fn dirty_frame_to_wire(
    pane: PaneId,
    dirty: DirtyFrame,
    kitty_flags: u8,
    mouse_tracking: bool,
    title: Option<String>,
) -> WireFrameUpdate {
    WireFrameUpdate {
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
            .map(|(y, row)| (y, row.into_iter().map(cell_to_wire).collect()))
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
