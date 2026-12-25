//! Platform-neutral keyboard and pointer input. A windowing backend translates its own events into these
//! types; nothing that consumes them knows about Wayland, XKB or evdev.

use iskra_vt::Key;

/// Modifier and lock state at the time of an input event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Super / Windows / Command.
    pub logo: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
}

/// One key press, repeat or release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInput {
    /// Physical key, independent of the keyboard layout. A key the layout gives another function
    /// (Escape on Caps Lock) is the key it acts as.
    pub key: Key,
    /// Text the key produced in the current layout with the current modifiers, if any.
    pub utf8: Option<String>,
    /// ASCII character the key stands for in the current layout with the current Shift state,
    /// whatever Ctrl makes of it: the `c` of `Ctrl+C`, the `_` of `Ctrl+_`.
    pub ctrl_char: Option<char>,
    /// The key is part of a dead key or Compose sequence, so it types nothing by itself.
    pub composing: bool,
    /// Codepoint the key produces without Shift, for the Kitty keyboard protocol (0 = unknown).
    pub unshifted_codepoint: u32,
}

impl KeyInput {
    /// `layout_char` is the character the key maps to in the active layout (an XKB keysym's
    /// character, for instance), in either case. Without one, a US layout is assumed.
    pub fn new(key: Key, layout_char: Option<char>, utf8: Option<String>) -> Self {
        let unshifted_codepoint = layout_char
            .map(|ch| ch.to_lowercase().next().unwrap_or(ch) as u32)
            .filter(|&cp| cp >= 0x20 && cp != 0x7F)
            .unwrap_or_else(|| us_layout_codepoint(key));
        Self {
            key,
            utf8,
            ctrl_char: None,
            composing: false,
            unshifted_codepoint,
        }
    }
}

/// A pointer button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Middle,
    Right,
    Other,
}

/// Scroll on one axis: `discrete` wheel clicks when the device reports them, else a smooth
/// `absolute` distance in logical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AxisInput {
    pub absolute: f64,
    pub discrete: i32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerKind {
    Enter,
    Leave,
    Motion,
    Press(PointerButton),
    Release(PointerButton),
    Axis {
        horizontal: AxisInput,
        vertical: AxisInput,
    },
}

/// One pointer event, positioned in logical surface coordinates (before the scale factor).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerInput {
    pub x: f64,
    pub y: f64,
    pub kind: PointerKind,
}

fn us_layout_codepoint(key: Key) -> u32 {
    match key {
        Key::KeyA => 'a' as u32,
        Key::KeyB => 'b' as u32,
        Key::KeyC => 'c' as u32,
        Key::KeyD => 'd' as u32,
        Key::KeyE => 'e' as u32,
        Key::KeyF => 'f' as u32,
        Key::KeyG => 'g' as u32,
        Key::KeyH => 'h' as u32,
        Key::KeyI => 'i' as u32,
        Key::KeyJ => 'j' as u32,
        Key::KeyK => 'k' as u32,
        Key::KeyL => 'l' as u32,
        Key::KeyM => 'm' as u32,
        Key::KeyN => 'n' as u32,
        Key::KeyO => 'o' as u32,
        Key::KeyP => 'p' as u32,
        Key::KeyQ => 'q' as u32,
        Key::KeyR => 'r' as u32,
        Key::KeyS => 's' as u32,
        Key::KeyT => 't' as u32,
        Key::KeyU => 'u' as u32,
        Key::KeyV => 'v' as u32,
        Key::KeyW => 'w' as u32,
        Key::KeyX => 'x' as u32,
        Key::KeyY => 'y' as u32,
        Key::KeyZ => 'z' as u32,
        Key::Digit0 => '0' as u32,
        Key::Digit1 => '1' as u32,
        Key::Digit2 => '2' as u32,
        Key::Digit3 => '3' as u32,
        Key::Digit4 => '4' as u32,
        Key::Digit5 => '5' as u32,
        Key::Digit6 => '6' as u32,
        Key::Digit7 => '7' as u32,
        Key::Digit8 => '8' as u32,
        Key::Digit9 => '9' as u32,
        Key::Minus => '-' as u32,
        Key::Equal => '=' as u32,
        Key::BracketLeft => '[' as u32,
        Key::BracketRight => ']' as u32,
        Key::Backslash => '\\' as u32,
        Key::Semicolon => ';' as u32,
        Key::Quote => '\'' as u32,
        Key::Backquote => '`' as u32,
        Key::Comma => ',' as u32,
        Key::Period => '.' as u32,
        Key::Slash => '/' as u32,
        Key::Space => ' ' as u32,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unshifted(key: Key, layout_char: Option<char>) -> u32 {
        KeyInput::new(key, layout_char, None).unshifted_codepoint
    }

    #[test]
    fn unshifted_codepoint_prefers_the_layout_and_falls_back_to_us() {
        // A layout character wins, lowercased.
        assert_eq!(unshifted(Key::KeyQ, Some('A')), 'a' as u32);
        assert_eq!(unshifted(Key::KeyY, Some('Ż')), 'ż' as u32);
        // Control characters are not usable; fall back to the physical key.
        assert_eq!(unshifted(Key::KeyC, Some('\u{3}')), 'c' as u32);
        assert_eq!(unshifted(Key::Slash, None), '/' as u32);
        // Keys without a character have none.
        assert_eq!(unshifted(Key::ArrowUp, None), 0);
    }
}
