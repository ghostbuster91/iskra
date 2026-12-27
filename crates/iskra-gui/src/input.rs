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

    /// The key as shortcuts name it: `ctrl+a` is the key labelled A, wherever the active layout has
    /// it. A key labelled with nothing a shortcut can name (Cyrillic letters) goes by its position,
    /// and so do the digits of a layout that types them with Shift (AZERTY).
    pub fn named_key(&self) -> Key {
        let is_digit = |key: Key| us_layout_codepoint(key).wrapping_sub('0' as u32) < 10;
        if us_layout_codepoint(self.key) == 0 {
            return self.key;
        }
        US_LAYOUT
            .iter()
            .find(|(_, ch)| *ch as u32 == self.unshifted_codepoint)
            .filter(|(_, ch)| ch.is_ascii_alphanumeric() || !is_digit(self.key))
            .map_or(self.key, |(key, _)| *key)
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

/// Scroll on one axis: wheel clicks when the device reports them (`value120`, or `discrete` from
/// an older compositor), else a smooth `absolute` distance in logical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AxisInput {
    pub absolute: f64,
    pub discrete: i32,
    /// Wheel movement in 120ths of a click, which a high-resolution wheel sends in parts.
    pub value120: i32,
    /// The fingers left the touchpad.
    pub stop: bool,
}

/// Turns the scroll events of one axis into whole steps, and keeps what is left of a step for the
/// next event: a touchpad moves by a few pixels at a time.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScrollSteps {
    rest: f64,
}

impl ScrollSteps {
    /// Smooth scrolling this far, in logical pixels, is one step.
    const STEP_PX: f64 = 15.0;

    pub fn add(&mut self, axis: AxisInput) -> i32 {
        let moved = if axis.value120 != 0 {
            f64::from(axis.value120) / 120.0
        } else if axis.discrete != 0 {
            f64::from(axis.discrete)
        } else {
            axis.absolute / Self::STEP_PX
        };
        if moved * self.rest < 0.0 {
            // Turning back starts from where the content is, not from half a step the other way.
            self.rest = 0.0;
        }
        let total = self.rest + moved;
        // Rounded so that 0.1 added ten times is a step.
        let steps = (total + total.signum() * 1e-6).trunc();
        self.rest = if axis.stop { 0.0 } else { total - steps };
        steps as i32
    }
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

/// What the keys that type a character have on a US layout, without Shift.
const US_LAYOUT: [(Key, char); 48] = [
    (Key::KeyA, 'a'),
    (Key::KeyB, 'b'),
    (Key::KeyC, 'c'),
    (Key::KeyD, 'd'),
    (Key::KeyE, 'e'),
    (Key::KeyF, 'f'),
    (Key::KeyG, 'g'),
    (Key::KeyH, 'h'),
    (Key::KeyI, 'i'),
    (Key::KeyJ, 'j'),
    (Key::KeyK, 'k'),
    (Key::KeyL, 'l'),
    (Key::KeyM, 'm'),
    (Key::KeyN, 'n'),
    (Key::KeyO, 'o'),
    (Key::KeyP, 'p'),
    (Key::KeyQ, 'q'),
    (Key::KeyR, 'r'),
    (Key::KeyS, 's'),
    (Key::KeyT, 't'),
    (Key::KeyU, 'u'),
    (Key::KeyV, 'v'),
    (Key::KeyW, 'w'),
    (Key::KeyX, 'x'),
    (Key::KeyY, 'y'),
    (Key::KeyZ, 'z'),
    (Key::Digit0, '0'),
    (Key::Digit1, '1'),
    (Key::Digit2, '2'),
    (Key::Digit3, '3'),
    (Key::Digit4, '4'),
    (Key::Digit5, '5'),
    (Key::Digit6, '6'),
    (Key::Digit7, '7'),
    (Key::Digit8, '8'),
    (Key::Digit9, '9'),
    (Key::Minus, '-'),
    (Key::Equal, '='),
    (Key::BracketLeft, '['),
    (Key::BracketRight, ']'),
    (Key::Backslash, '\\'),
    (Key::Semicolon, ';'),
    (Key::Quote, '\''),
    (Key::Backquote, '`'),
    (Key::Comma, ','),
    (Key::Period, '.'),
    (Key::Slash, '/'),
    (Key::Space, ' '),
];

/// 0 for a key that types nothing there.
fn us_layout_codepoint(key: Key) -> u32 {
    let typed = US_LAYOUT.iter().find(|(k, _)| *k == key);
    typed.map_or(0, |(_, ch)| *ch as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unshifted(key: Key, layout_char: Option<char>) -> u32 {
        KeyInput::new(key, layout_char, None).unshifted_codepoint
    }

    #[test]
    fn shortcuts_name_a_key_by_its_label() {
        let named = |key, label| KeyInput::new(key, Some(label), None).named_key();
        // AZERTY: the letters move, the digits are typed with Shift.
        assert_eq!(named(Key::KeyQ, 'a'), Key::KeyA);
        assert_eq!(named(Key::Semicolon, 'm'), Key::KeyM);
        assert_eq!(named(Key::Digit1, '&'), Key::Digit1);
        assert_eq!(named(Key::Digit6, '-'), Key::Digit6);
        // Dvorak and German.
        assert_eq!(named(Key::KeyI, 'c'), Key::KeyC);
        assert_eq!(named(Key::Slash, '-'), Key::Minus);
        assert_eq!(named(Key::Minus, 'ß'), Key::Minus);
        // Cyrillic, and keys that are not letters at all.
        assert_eq!(named(Key::KeyC, 'с'), Key::KeyC);
        assert_eq!(named(Key::Numpad1, '1'), Key::Numpad1);
        assert_eq!(
            KeyInput::new(Key::Enter, None, None).named_key(),
            Key::Enter
        );
    }

    #[test]
    fn small_scroll_events_add_up_to_steps() {
        let px = |absolute| AxisInput {
            absolute,
            ..AxisInput::default()
        };
        let total = |events: &[AxisInput]| -> Vec<i32> {
            let mut steps = ScrollSteps::default();
            events.iter().map(|e| steps.add(*e)).collect()
        };
        assert_eq!(total(&[px(5.0); 6]), [0, 0, 1, 0, 0, 1]);
        assert_eq!(total(&[px(-1.5); 10]).iter().sum::<i32>(), -1);
        assert_eq!(total(&[px(40.0), px(5.0)]), [2, 1]);
        // Turning back, or lifting the fingers, drops the part of a step.
        assert_eq!(total(&[px(14.0), px(-14.0), px(-1.0)]), [0, 0, -1]);
        let stop = AxisInput {
            stop: true,
            ..AxisInput::default()
        };
        assert_eq!(total(&[px(14.0), stop, px(14.0)]), [0, 0, 0]);
        // Wheels: whole clicks, and a high-resolution one that sends quarters of them.
        let wheel = |value120| AxisInput {
            absolute: 10.0,
            value120,
            ..AxisInput::default()
        };
        assert_eq!(total(&[wheel(120), wheel(240)]), [1, 2]);
        assert_eq!(total(&[wheel(30); 4]), [0, 0, 0, 1]);
        let click = AxisInput {
            absolute: 10.0,
            discrete: -1,
            ..AxisInput::default()
        };
        assert_eq!(total(&[click]), [-1]);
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
