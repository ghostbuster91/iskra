//! Translation from AppKit key events to platform-neutral [`KeyInput`], as plain functions of
//! what an `NSEvent` carries, so the rules are tested without a window.
//!
//! macOS has no AltGr: both Option keys compose characters (`Option+a` is `ą` on a Polish
//! layout). Terminals need an Alt too, so the two keys are split the way a PC keyboard splits
//! them: the left Option is Alt and types nothing by itself, the right Option composes.

// Built for tests on every platform, where nothing but the tests calls it.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use iskra_gui::input::{InputMods, KeyInput};
use iskra_vt::Key;

/// `NSEventModifierFlags` bits.
const CAPS_LOCK: usize = 1 << 16;
const SHIFT: usize = 1 << 17;
const CONTROL: usize = 1 << 18;
const OPTION: usize = 1 << 19;
const COMMAND: usize = 1 << 20;
/// Device-dependent bits in the same word that say which of a pair of keys is down
/// (`NX_DEVICE*KEYMASK` in IOKit's `IOLLEvent.h`).
const LEFT_CONTROL: usize = 0x0001;
const LEFT_SHIFT: usize = 0x0002;
const RIGHT_SHIFT: usize = 0x0004;
const LEFT_COMMAND: usize = 0x0008;
const RIGHT_COMMAND: usize = 0x0010;
const LEFT_OPTION: usize = 0x0020;
const RIGHT_OPTION: usize = 0x0040;
const RIGHT_CONTROL: usize = 0x2000;

/// Only the right Option key is down: it composes characters and is not Alt.
fn composing(flags: usize) -> bool {
    flags & OPTION != 0 && flags & RIGHT_OPTION != 0 && flags & LEFT_OPTION == 0
}

pub fn input_mods(flags: usize) -> InputMods {
    InputMods {
        ctrl: flags & CONTROL != 0,
        alt: flags & OPTION != 0 && !composing(flags),
        shift: flags & SHIFT != 0,
        logo: flags & COMMAND != 0,
        caps_lock: flags & CAPS_LOCK != 0,
        // A Mac keypad always types digits; there is no lock to report.
        num_lock: false,
    }
}

/// How the text of a key press is found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSource {
    /// A shortcut: the key carries no text.
    None,
    /// `characters`: Control already applied (`Ctrl+C` is `\x03`).
    Characters,
    /// `charactersIgnoringModifiers`: the key's own character with Alt held.
    IgnoringModifiers,
    /// The input system (`interpretKeyEvents:`), for dead keys, composed characters and input
    /// methods. Whatever it does not turn into text falls back to `characters`.
    InputSystem,
}

pub fn text_source(flags: usize) -> TextSource {
    let mods = input_mods(flags);
    if mods.logo {
        TextSource::None
    } else if mods.ctrl {
        TextSource::Characters
    } else if mods.alt {
        TextSource::IgnoringModifiers
    } else {
        TextSource::InputSystem
    }
}

/// Whether a `performKeyEquivalent:` event belongs to iskra's own key handler rather than the
/// menu bar (`Cmd+H`, `Cmd+Q`) or AppKit's default responder path.
///
/// In AppKit, key presses with Command held are dispatched through `performKeyEquivalent:` and
/// never reach `keyDown:`. The window gets first crack before the main menu, so returning `false`
/// here for bare `Cmd+H`/`Cmd+Q` lets the menu handle them while every other `Cmd+...` chord
/// goes through `key_down` into `AppCore`.
pub fn claim_key_equivalent(flags: usize, ignoring_modifiers: Option<&str>) -> bool {
    let bare = flags & (CONTROL | OPTION | SHIFT) == 0;
    let menu_key = ignoring_modifiers
        .is_some_and(|s| s.eq_ignore_ascii_case("h") || s.eq_ignore_ascii_case("q"));
    flags & COMMAND != 0 && !(bare && menu_key)
}

/// AppKit reports arrows, function keys and the like as private-use characters
/// (`NSUpArrowFunctionKey` is U+F700), which are neither text nor a layout's character.
fn is_function_key_char(ch: char) -> bool {
    ('\u{F700}'..='\u{F8FF}').contains(&ch)
}

/// Text worth sending for a key.
pub fn usable_text(text: Option<String>) -> Option<String> {
    text.filter(|t| !t.is_empty() && !t.chars().any(is_function_key_char))
}

/// Text from the input system that is not the text of the key that brought it, if one did.
pub fn text_input(text: Option<String>) -> KeyInput {
    KeyInput::new(Key::Unidentified, None, usable_text(text))
}

/// `ignoring_modifiers` is `charactersIgnoringModifiers`: the key's character in the active
/// layout with Shift applied and nothing else.
pub fn key_input(
    key_code: u16,
    flags: usize,
    ignoring_modifiers: Option<&str>,
    utf8: Option<String>,
) -> KeyInput {
    let shift = flags & SHIFT != 0;
    let mut chars = ignoring_modifiers.unwrap_or_default().chars();
    // For shifted symbols (`!` on `1`) the layout character is not the unshifted one: leave
    // `KeyInput::new` to fall back to the physical key, as the Wayland shell does.
    let layout_char = match (chars.next(), chars.next()) {
        (Some(ch), None) if !is_function_key_char(ch) => {
            Some(ch).filter(|ch| !shift || ch.is_alphabetic())
        }
        _ => None,
    };
    KeyInput::new(key_code_to_key(key_code), layout_char, usable_text(utf8))
}

/// For a `flagsChanged:` event, which reports a modifier key by its key code: the key, and
/// whether it went down.
pub fn modifier_key(key_code: u16, flags: usize) -> Option<(Key, bool)> {
    let (key, bit) = match key_code {
        0x38 => (Key::ShiftLeft, LEFT_SHIFT),
        0x3C => (Key::ShiftRight, RIGHT_SHIFT),
        0x3B => (Key::ControlLeft, LEFT_CONTROL),
        0x3E => (Key::ControlRight, RIGHT_CONTROL),
        0x3A => (Key::AltLeft, LEFT_OPTION),
        0x3D => (Key::AltRight, RIGHT_OPTION),
        0x37 => (Key::MetaLeft, LEFT_COMMAND),
        0x36 => (Key::MetaRight, RIGHT_COMMAND),
        0x39 => (Key::CapsLock, CAPS_LOCK),
        _ => return None,
    };
    Some((key, flags & bit != 0))
}

/// Virtual key codes (`kVK_*` in Carbon's `Events.h`) name positions on the keyboard, whatever
/// the layout, like the W3C codes [`Key`] is made of.
pub fn key_code_to_key(key_code: u16) -> Key {
    match key_code {
        0x00 => Key::KeyA,
        0x01 => Key::KeyS,
        0x02 => Key::KeyD,
        0x03 => Key::KeyF,
        0x04 => Key::KeyH,
        0x05 => Key::KeyG,
        0x06 => Key::KeyZ,
        0x07 => Key::KeyX,
        0x08 => Key::KeyC,
        0x09 => Key::KeyV,
        0x0A => Key::IntlBackslash,
        0x0B => Key::KeyB,
        0x0C => Key::KeyQ,
        0x0D => Key::KeyW,
        0x0E => Key::KeyE,
        0x0F => Key::KeyR,
        0x10 => Key::KeyY,
        0x11 => Key::KeyT,
        0x12 => Key::Digit1,
        0x13 => Key::Digit2,
        0x14 => Key::Digit3,
        0x15 => Key::Digit4,
        0x16 => Key::Digit6,
        0x17 => Key::Digit5,
        0x18 => Key::Equal,
        0x19 => Key::Digit9,
        0x1A => Key::Digit7,
        0x1B => Key::Minus,
        0x1C => Key::Digit8,
        0x1D => Key::Digit0,
        0x1E => Key::BracketRight,
        0x1F => Key::KeyO,
        0x20 => Key::KeyU,
        0x21 => Key::BracketLeft,
        0x22 => Key::KeyI,
        0x23 => Key::KeyP,
        0x24 => Key::Enter,
        0x25 => Key::KeyL,
        0x26 => Key::KeyJ,
        0x27 => Key::Quote,
        0x28 => Key::KeyK,
        0x29 => Key::Semicolon,
        0x2A => Key::Backslash,
        0x2B => Key::Comma,
        0x2C => Key::Slash,
        0x2D => Key::KeyN,
        0x2E => Key::KeyM,
        0x2F => Key::Period,
        0x30 => Key::Tab,
        0x31 => Key::Space,
        0x32 => Key::Backquote,
        0x33 => Key::Backspace,
        0x35 => Key::Escape,
        0x36 => Key::MetaRight,
        0x37 => Key::MetaLeft,
        0x38 => Key::ShiftLeft,
        0x39 => Key::CapsLock,
        0x3A => Key::AltLeft,
        0x3B => Key::ControlLeft,
        0x3C => Key::ShiftRight,
        0x3D => Key::AltRight,
        0x3E => Key::ControlRight,
        0x3F => Key::Fn,
        0x40 => Key::F17,
        0x41 => Key::NumpadDecimal,
        0x43 => Key::NumpadMultiply,
        0x45 => Key::NumpadAdd,
        0x47 => Key::NumLock,
        0x4B => Key::NumpadDivide,
        0x4C => Key::NumpadEnter,
        0x4E => Key::NumpadSubtract,
        0x4F => Key::F18,
        0x50 => Key::F19,
        0x51 => Key::NumpadEqual,
        0x52 => Key::Numpad0,
        0x53 => Key::Numpad1,
        0x54 => Key::Numpad2,
        0x55 => Key::Numpad3,
        0x56 => Key::Numpad4,
        0x57 => Key::Numpad5,
        0x58 => Key::Numpad6,
        0x59 => Key::Numpad7,
        0x5A => Key::F20,
        0x5B => Key::Numpad8,
        0x5C => Key::Numpad9,
        0x5D => Key::IntlYen,
        0x5E => Key::IntlRo,
        0x5F => Key::NumpadComma,
        0x60 => Key::F5,
        0x61 => Key::F6,
        0x62 => Key::F7,
        0x63 => Key::F3,
        0x64 => Key::F8,
        0x65 => Key::F9,
        0x67 => Key::F11,
        0x69 => Key::F13,
        0x6A => Key::F16,
        0x6B => Key::F14,
        0x6D => Key::F10,
        0x6E => Key::ContextMenu,
        0x6F => Key::F12,
        0x71 => Key::F15,
        0x72 => Key::Insert,
        0x73 => Key::Home,
        0x74 => Key::PageUp,
        0x75 => Key::Delete,
        0x76 => Key::F4,
        0x77 => Key::End,
        0x78 => Key::F2,
        0x79 => Key::PageDown,
        0x7A => Key::F1,
        0x7B => Key::ArrowLeft,
        0x7C => Key::ArrowRight,
        0x7D => Key::ArrowDown,
        0x7E => Key::ArrowUp,
        _ => Key::Unidentified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_option_is_alt_and_right_option_composes() {
        let left = OPTION | LEFT_OPTION;
        assert!(input_mods(left).alt);
        assert_eq!(text_source(left), TextSource::IgnoringModifiers);

        // The right one is AltGr in all but name: no Alt, and the text is what it composes.
        let right = OPTION | RIGHT_OPTION;
        assert!(!input_mods(right).alt);
        assert_eq!(text_source(right), TextSource::InputSystem);

        // Both down, or an event that does not say which (a synthetic one): Alt.
        assert!(input_mods(OPTION | LEFT_OPTION | RIGHT_OPTION).alt);
        assert!(input_mods(OPTION).alt);
    }

    #[test]
    fn modifiers_decide_where_a_keys_text_comes_from() {
        assert_eq!(text_source(0), TextSource::InputSystem);
        assert_eq!(text_source(SHIFT | CAPS_LOCK), TextSource::InputSystem);
        assert_eq!(text_source(CONTROL), TextSource::Characters);
        assert_eq!(text_source(CONTROL | OPTION), TextSource::Characters);
        // Command makes it a shortcut, whatever else is held.
        assert_eq!(text_source(COMMAND | CONTROL | SHIFT), TextSource::None);

        let m = input_mods(COMMAND | SHIFT | CAPS_LOCK);
        assert!(m.logo && m.shift && m.caps_lock && !m.ctrl && !m.alt && !m.num_lock);
    }

    #[test]
    fn key_input_keeps_the_physical_key_and_takes_the_codepoint_from_the_layout() {
        // Shift+b on a US layout.
        let k = key_input(0x0B, SHIFT, Some("B"), Some("B".into()));
        assert_eq!(k.key, Key::KeyB);
        assert_eq!(k.utf8.as_deref(), Some("B"));
        assert_eq!(k.unshifted_codepoint, 'b' as u32);

        // Shift+1 -> '!' keeps the unshifted base codepoint ('1'), not '!'.
        let k = key_input(0x12, SHIFT, Some("!"), Some("!".into()));
        assert_eq!((k.key, k.unshifted_codepoint), (Key::Digit1, '1' as u32));
        assert_eq!(k.utf8.as_deref(), Some("!"));

        // Right Option+a on a Polish layout: the text is composed, the key is still `a`.
        let k = key_input(0x00, OPTION | RIGHT_OPTION, Some("a"), Some("ą".into()));
        assert_eq!((k.key, k.unshifted_codepoint), (Key::KeyA, 'a' as u32));
        assert_eq!(k.utf8.as_deref(), Some("ą"));

        // The same physical key on a layout that puts another letter there.
        let k = key_input(0x0B, 0, Some("x"), Some("x".into()));
        assert_eq!((k.key, k.unshifted_codepoint), (Key::KeyB, 'x' as u32));

        // Ctrl+C: the control character is the text, the codepoint is the letter's.
        let k = key_input(0x08, CONTROL, Some("c"), Some("\u{3}".into()));
        assert_eq!(k.utf8.as_deref(), Some("\u{3}"));
        assert_eq!(k.unshifted_codepoint, 'c' as u32);
    }

    #[test]
    fn function_keys_carry_no_text() {
        // AppKit's "character" for the up arrow is U+F700.
        let k = key_input(0x7E, 0, Some("\u{F700}"), Some("\u{F700}".into()));
        assert_eq!(
            (k.key, k.utf8, k.unshifted_codepoint),
            (Key::ArrowUp, None, 0)
        );
        assert_eq!(usable_text(Some(String::new())), None);
        // Return, Tab and Backspace are text, as they are from XKB.
        let k = key_input(0x24, 0, Some("\r"), Some("\r".into()));
        assert_eq!((k.key, k.utf8.as_deref()), (Key::Enter, Some("\r")));
        assert_eq!(key_code_to_key(0xFFFF), Key::Unidentified);
    }

    #[test]
    fn a_modifier_key_reports_which_side_and_which_way() {
        assert_eq!(
            modifier_key(0x38, SHIFT | LEFT_SHIFT),
            Some((Key::ShiftLeft, true))
        );
        // The right Shift went up while the left one is still down.
        assert_eq!(
            modifier_key(0x3C, SHIFT | LEFT_SHIFT),
            Some((Key::ShiftRight, false))
        );
        assert_eq!(
            modifier_key(0x3D, OPTION | RIGHT_OPTION),
            Some((Key::AltRight, true))
        );
        assert_eq!(modifier_key(0x36, 0), Some((Key::MetaRight, false)));
        assert_eq!(modifier_key(0x39, CAPS_LOCK), Some((Key::CapsLock, true)));
        assert_eq!(modifier_key(0x00, 0), None);
    }

    #[test]
    fn key_equivalents_leave_bare_cmd_h_and_cmd_q_to_the_menu() {
        // Bare Cmd+H and Cmd+Q (with or without Caps Lock) belong to the app menu.
        assert!(!claim_key_equivalent(COMMAND, Some("h")));
        assert!(!claim_key_equivalent(COMMAND, Some("q")));
        assert!(!claim_key_equivalent(COMMAND | CAPS_LOCK, Some("H")));
        assert!(!claim_key_equivalent(COMMAND | CAPS_LOCK, Some("Q")));

        // Every other Cmd chord belongs to iskra's keybindings / Kitty keyboard.
        assert!(claim_key_equivalent(COMMAND, Some("c")));
        assert!(claim_key_equivalent(COMMAND, Some("v")));
        assert!(claim_key_equivalent(COMMAND, Some("1")));
        assert!(claim_key_equivalent(COMMAND | SHIFT, Some("H")));
        assert!(claim_key_equivalent(COMMAND | SHIFT, Some("Q")));
        assert!(claim_key_equivalent(COMMAND | CONTROL, Some("q")));
        assert!(claim_key_equivalent(
            COMMAND | OPTION | RIGHT_OPTION,
            Some("h")
        ));
        assert!(claim_key_equivalent(COMMAND, None));

        // Events without Command are left to AppKit's normal responder chain.
        assert!(!claim_key_equivalent(0, Some("c")));
        assert!(!claim_key_equivalent(CONTROL, Some("c")));
    }
}
