//! Translation from Wayland/XKB keyboard events (SCTK) to platform-neutral [`KeyInput`].

use iskra_gui::input::{InputMods, KeyInput};
use iskra_vt::Key;
use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keysym, Modifiers};

pub fn key_input(event: KeyEvent, mods: InputMods, pressed: bool) -> KeyInput {
    // SCTK's `KeyEvent.keysym` is post-modifier (`Shift+1` -> `'!'`, `Shift+/` -> `'?'`).
    // For shifted non-letter symbols, let `KeyInput::new` fall back to the unshifted physical key
    // codepoint rather than sending `'!'` as `unshifted_codepoint` under Kitty keyboard protocol.
    let layout_char = event
        .keysym
        .key_char()
        .filter(|&ch| !mods.shift || ch.is_alphabetic());
    let ctrl_char = event.keysym.key_char().filter(|ch| matches!(ch, ' '..='~'));
    // SCTK gives an empty string for a key that types nothing, and none at all while its compose
    // state is in the middle of a sequence. With Ctrl or Alt held a dead key is a shortcut.
    let composing = pressed
        && event.utf8.is_none()
        && !(mods.ctrl || mods.alt || mods.logo)
        && !event.keysym.is_modifier_key()
        && event.keysym != Keysym::NoSymbol;
    let key = physical_key(event.raw_code, event.keysym);
    KeyInput {
        ctrl_char,
        composing,
        ..KeyInput::new(key, layout_char, event.utf8)
    }
}

/// The key at `raw_code`, unless the layout moved a function there or away (`caps:escape`,
/// `ctrl:swapcaps`): those are where the layout says.
pub fn physical_key(raw_code: u32, keysym: Keysym) -> Key {
    if let Some(key) = function_key(keysym).or_else(|| keypad_function(keysym)) {
        return key;
    }
    let key = evdev_to_ghostty_key(raw_code);
    let moved_away = keysym != Keysym::NoSymbol && US_FUNCTION_KEYS.contains(&key);
    if moved_away { Key::Unidentified } else { key }
}

/// Keys [`function_key`] finds by keysym, so never by position when they have another one. The
/// Alt keys are left out: the right one is a level shift with many keysyms.
const US_FUNCTION_KEYS: [Key; 9] = [
    Key::Escape,
    Key::Backspace,
    Key::Tab,
    Key::Enter,
    Key::CapsLock,
    Key::ControlLeft,
    Key::ControlRight,
    Key::MetaLeft,
    Key::MetaRight,
];

/// Whether a key does something else than type a character.
pub fn has_function(keysym: Keysym) -> bool {
    function_key(keysym).is_some() || keypad_function(keysym).is_some()
}

/// What a key of the keypad does without Num Lock.
fn keypad_function(keysym: Keysym) -> Option<Key> {
    Some(match keysym {
        Keysym::KP_Up => Key::NumpadUp,
        Keysym::KP_Down => Key::NumpadDown,
        Keysym::KP_Left => Key::NumpadLeft,
        Keysym::KP_Right => Key::NumpadRight,
        Keysym::KP_Home => Key::NumpadHome,
        Keysym::KP_End => Key::NumpadEnd,
        Keysym::KP_Page_Up => Key::NumpadPageUp,
        Keysym::KP_Page_Down => Key::NumpadPageDown,
        Keysym::KP_Insert => Key::NumpadInsert,
        Keysym::KP_Delete => Key::NumpadDelete,
        Keysym::KP_Begin => Key::NumpadBegin,
        _ => return None,
    })
}

fn function_key(keysym: Keysym) -> Option<Key> {
    Some(match keysym {
        Keysym::Escape => Key::Escape,
        Keysym::BackSpace => Key::Backspace,
        Keysym::Tab | Keysym::ISO_Left_Tab => Key::Tab,
        Keysym::Return => Key::Enter,
        Keysym::Caps_Lock => Key::CapsLock,
        Keysym::Num_Lock => Key::NumLock,
        Keysym::Scroll_Lock => Key::ScrollLock,
        Keysym::Shift_L => Key::ShiftLeft,
        Keysym::Shift_R => Key::ShiftRight,
        Keysym::Control_L => Key::ControlLeft,
        Keysym::Control_R => Key::ControlRight,
        // Shift+Alt is Meta on a US layout.
        Keysym::Alt_L | Keysym::Meta_L => Key::AltLeft,
        Keysym::Alt_R | Keysym::Meta_R | Keysym::ISO_Level3_Shift => Key::AltRight,
        Keysym::Super_L => Key::MetaLeft,
        Keysym::Super_R => Key::MetaRight,
        Keysym::Menu => Key::ContextMenu,
        Keysym::Print => Key::PrintScreen,
        Keysym::Pause => Key::Pause,
        Keysym::Home => Key::Home,
        Keysym::End => Key::End,
        Keysym::Page_Up => Key::PageUp,
        Keysym::Page_Down => Key::PageDown,
        Keysym::Up => Key::ArrowUp,
        Keysym::Down => Key::ArrowDown,
        Keysym::Left => Key::ArrowLeft,
        Keysym::Right => Key::ArrowRight,
        Keysym::Insert => Key::Insert,
        Keysym::Delete => Key::Delete,
        Keysym::F1 => Key::F1,
        Keysym::F2 => Key::F2,
        Keysym::F3 => Key::F3,
        Keysym::F4 => Key::F4,
        Keysym::F5 => Key::F5,
        Keysym::F6 => Key::F6,
        Keysym::F7 => Key::F7,
        Keysym::F8 => Key::F8,
        Keysym::F9 => Key::F9,
        Keysym::F10 => Key::F10,
        Keysym::F11 => Key::F11,
        Keysym::F12 => Key::F12,
        Keysym::F13 => Key::F13,
        Keysym::F14 => Key::F14,
        Keysym::F15 => Key::F15,
        Keysym::F16 => Key::F16,
        Keysym::F17 => Key::F17,
        Keysym::F18 => Key::F18,
        Keysym::F19 => Key::F19,
        Keysym::F20 => Key::F20,
        Keysym::F21 => Key::F21,
        Keysym::F22 => Key::F22,
        Keysym::F23 => Key::F23,
        Keysym::F24 => Key::F24,
        _ => return None,
    })
}

pub fn input_mods(m: Modifiers) -> InputMods {
    InputMods {
        ctrl: m.ctrl,
        alt: m.alt,
        shift: m.shift,
        logo: m.logo,
        caps_lock: m.caps_lock,
        num_lock: m.num_lock,
    }
}

pub fn evdev_to_ghostty_key(raw_code: u32) -> Key {
    match raw_code {
        1 => Key::Escape,
        2 => Key::Digit1,
        3 => Key::Digit2,
        4 => Key::Digit3,
        5 => Key::Digit4,
        6 => Key::Digit5,
        7 => Key::Digit6,
        8 => Key::Digit7,
        9 => Key::Digit8,
        10 => Key::Digit9,
        11 => Key::Digit0,
        12 => Key::Minus,
        13 => Key::Equal,
        14 => Key::Backspace,
        15 => Key::Tab,
        16 => Key::KeyQ,
        17 => Key::KeyW,
        18 => Key::KeyE,
        19 => Key::KeyR,
        20 => Key::KeyT,
        21 => Key::KeyY,
        22 => Key::KeyU,
        23 => Key::KeyI,
        24 => Key::KeyO,
        25 => Key::KeyP,
        26 => Key::BracketLeft,
        27 => Key::BracketRight,
        28 => Key::Enter,
        29 => Key::ControlLeft,
        30 => Key::KeyA,
        31 => Key::KeyS,
        32 => Key::KeyD,
        33 => Key::KeyF,
        34 => Key::KeyG,
        35 => Key::KeyH,
        36 => Key::KeyJ,
        37 => Key::KeyK,
        38 => Key::KeyL,
        39 => Key::Semicolon,
        40 => Key::Quote,
        41 => Key::Backquote,
        42 => Key::ShiftLeft,
        43 => Key::Backslash,
        44 => Key::KeyZ,
        45 => Key::KeyX,
        46 => Key::KeyC,
        47 => Key::KeyV,
        48 => Key::KeyB,
        49 => Key::KeyN,
        50 => Key::KeyM,
        51 => Key::Comma,
        52 => Key::Period,
        53 => Key::Slash,
        54 => Key::ShiftRight,
        55 => Key::NumpadMultiply,
        56 => Key::AltLeft,
        57 => Key::Space,
        58 => Key::CapsLock,
        59 => Key::F1,
        60 => Key::F2,
        61 => Key::F3,
        62 => Key::F4,
        63 => Key::F5,
        64 => Key::F6,
        65 => Key::F7,
        66 => Key::F8,
        67 => Key::F9,
        68 => Key::F10,
        69 => Key::NumLock,
        70 => Key::ScrollLock,
        71 => Key::Numpad7,
        72 => Key::Numpad8,
        73 => Key::Numpad9,
        74 => Key::NumpadSubtract,
        75 => Key::Numpad4,
        76 => Key::Numpad5,
        77 => Key::Numpad6,
        78 => Key::NumpadAdd,
        79 => Key::Numpad1,
        80 => Key::Numpad2,
        81 => Key::Numpad3,
        82 => Key::Numpad0,
        83 => Key::NumpadDecimal,
        86 => Key::IntlBackslash,
        87 => Key::F11,
        88 => Key::F12,
        89 => Key::IntlRo,
        96 => Key::NumpadEnter,
        97 => Key::ControlRight,
        98 => Key::NumpadDivide,
        99 => Key::PrintScreen,
        100 => Key::AltRight,
        102 => Key::Home,
        103 => Key::ArrowUp,
        104 => Key::PageUp,
        105 => Key::ArrowLeft,
        106 => Key::ArrowRight,
        107 => Key::End,
        108 => Key::ArrowDown,
        109 => Key::PageDown,
        110 => Key::Insert,
        111 => Key::Delete,
        117 => Key::NumpadEqual,
        119 => Key::Pause,
        121 => Key::NumpadComma,
        124 => Key::IntlYen,
        125 => Key::MetaLeft,
        126 => Key::MetaRight,
        127 => Key::ContextMenu,
        183 => Key::F13,
        184 => Key::F14,
        185 => Key::F15,
        186 => Key::F16,
        187 => Key::F17,
        188 => Key::F18,
        189 => Key::F19,
        190 => Key::F20,
        191 => Key::F21,
        192 => Key::F22,
        193 => Key::F23,
        194 => Key::F24,
        _ => Key::Unidentified,
    }
}

#[cfg(test)]
mod tests {
    use iskra_config::chords::KEY_NAMES;
    use iskra_gui::keys::config_key_name;

    use super::*;

    fn event(raw_code: u32, keysym: Keysym, utf8: Option<&str>) -> KeyEvent {
        KeyEvent {
            time: 0,
            raw_code,
            keysym,
            utf8: utf8.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn key_input_keeps_the_physical_key_and_takes_the_codepoint_from_the_keysym() {
        // Shift+b on a US layout.
        let k = key_input(event(48, Keysym::from_char('B'), Some("B")), shift(), true);
        assert_eq!(k.key, Key::KeyB);
        assert_eq!(k.utf8.as_deref(), Some("B"));
        assert_eq!(k.unshifted_codepoint, 'b' as u32);

        // Shift+1 -> '!' must keep the unshifted base codepoint ('1'), not '!'.
        let k = key_input(event(2, Keysym::from_char('!'), Some("!")), shift(), true);
        assert_eq!(k.key, Key::Digit1);
        assert_eq!(k.utf8.as_deref(), Some("!"));
        assert_eq!(k.unshifted_codepoint, '1' as u32);

        // The same physical key on a layout that puts another letter there.
        let k = key_input(
            event(48, Keysym::from_char('x'), Some("x")),
            InputMods::default(),
            true,
        );
        assert_eq!(k.key, Key::KeyB);
        assert_eq!(k.unshifted_codepoint, 'x' as u32);

        // No keysym character: the US fallback for the physical key.
        let k = key_input(
            event(53, Keysym::NoSymbol, None),
            InputMods::default(),
            true,
        );
        assert_eq!((k.key, k.unshifted_codepoint), (Key::Slash, '/' as u32));
        assert_eq!(evdev_to_ghostty_key(9999), Key::Unidentified);
    }

    /// A name the config takes and no key has is a binding that never fires.
    #[test]
    fn every_key_name_of_the_config_is_a_key_on_the_keyboard() {
        let names = |it: &mut dyn Iterator<Item = &'static str>| {
            it.collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(
            names(&mut (0..256).filter_map(|raw| config_key_name(evdev_to_ghostty_key(raw)))),
            names(&mut KEY_NAMES.iter().map(|(name, _)| *name)),
        );
    }

    fn shift() -> InputMods {
        InputMods {
            shift: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_function_the_layout_moved_is_the_key_it_acts_as() {
        let key = |raw, keysym| key_input(event(raw, keysym, Some("")), shift(), true).key;
        // caps:escape, and ctrl:swapcaps both ways.
        assert_eq!(key(58, Keysym::Escape), Key::Escape);
        assert_eq!(key(58, Keysym::Control_L), Key::ControlLeft);
        assert_eq!(key(29, Keysym::Caps_Lock), Key::CapsLock);
        // Backspace on Caps Lock (Colemak), a letter on it, and Compose on the Super key.
        assert_eq!(key(58, Keysym::BackSpace), Key::Backspace);
        assert_eq!(key(58, Keysym::from_char('x')), Key::Unidentified);
        assert_eq!(key(126, Keysym::Multi_key), Key::Unidentified);
        // Where nothing moved, and the keypad with and without Num Lock.
        assert_eq!(key(15, Keysym::ISO_Left_Tab), Key::Tab);
        assert_eq!(key(56, Keysym::Meta_L), Key::AltLeft);
        assert_eq!(key(71, Keysym::KP_Home), Key::NumpadHome);
        assert_eq!(key(83, Keysym::KP_Delete), Key::NumpadDelete);
        assert_eq!(key(71, Keysym::KP_7), Key::Numpad7);
        assert_eq!(key(96, Keysym::KP_Enter), Key::NumpadEnter);
        // Most layouts have other functions on F13 and up; some have them where they are.
        assert_eq!(key(183, Keysym::XF86_Tools), Key::F13);
        assert_eq!(key(194, Keysym::NoSymbol), Key::F24);
        assert_eq!(key(58, Keysym::F13), Key::F13);
        // Japanese and Brazilian keyboards, and the keypads of some.
        assert_eq!(key(89, Keysym::from_char('\\')), Key::IntlRo);
        assert_eq!(key(124, Keysym::from_char('\\')), Key::IntlYen);
        assert_eq!(key(117, Keysym::KP_Equal), Key::NumpadEqual);
        assert_eq!(key(121, Keysym::KP_Separator), Key::NumpadComma);
    }

    #[test]
    fn a_dead_key_is_composing_and_ctrl_keeps_the_layouts_character() {
        let none = InputMods::default();
        let ctrl = InputMods {
            ctrl: true,
            ..Default::default()
        };
        let composing = |keysym, utf8, mods, pressed| {
            key_input(event(40, keysym, utf8), mods, pressed).composing
        };
        assert!(composing(Keysym::dead_acute, None, none, true));
        assert!(composing(Keysym::from_char('q'), None, none, true));
        assert!(!composing(Keysym::from_char('é'), Some("é"), none, true));
        assert!(!composing(Keysym::dead_acute, None, none, false));
        assert!(!composing(Keysym::dead_acute, None, ctrl, true));
        assert!(!composing(Keysym::Shift_L, None, none, true));
        assert!(!composing(Keysym::Up, Some(""), none, true));

        // Ctrl+C on Dvorak, where `c` is on the key labelled I; Ctrl+_ ; Ctrl+С in Russian.
        let k = key_input(event(23, Keysym::from_char('c'), Some("\u{3}")), ctrl, true);
        assert_eq!((k.key, k.ctrl_char), (Key::KeyI, Some('c')));
        let ctrl_shift = InputMods {
            shift: true,
            ..ctrl
        };
        let k = key_input(
            event(12, Keysym::underscore, Some("\u{1f}")),
            ctrl_shift,
            true,
        );
        assert_eq!(k.ctrl_char, Some('_'));
        let k = key_input(event(46, Keysym::Cyrillic_es, Some("с")), ctrl, true);
        assert_eq!((k.key, k.ctrl_char), (Key::KeyC, None));
    }

    #[test]
    fn input_mods_copies_every_flag() {
        let m = input_mods(Modifiers {
            ctrl: true,
            logo: true,
            num_lock: true,
            ..Default::default()
        });
        assert_eq!(
            m,
            InputMods {
                ctrl: true,
                logo: true,
                num_lock: true,
                ..Default::default()
            }
        );
    }
}
