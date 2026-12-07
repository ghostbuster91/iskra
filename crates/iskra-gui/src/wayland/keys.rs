//! Translation from Wayland/XKB keyboard events (SCTK) to platform-neutral [`KeyInput`].

use iskra_gui::input::{InputMods, KeyInput};
use iskra_vt::Key;
use smithay_client_toolkit::seat::keyboard::{KeyEvent, Modifiers};

pub fn key_input(event: KeyEvent, shift: bool) -> KeyInput {
    // SCTK's `KeyEvent.keysym` is post-modifier (`Shift+1` -> `'!'`, `Shift+/` -> `'?'`).
    // For shifted non-letter symbols, let `KeyInput::new` fall back to the unshifted physical key
    // codepoint rather than sending `'!'` as `unshifted_codepoint` under Kitty keyboard protocol.
    let layout_char = event
        .keysym
        .key_char()
        .filter(|&ch| !shift || ch.is_alphabetic());
    KeyInput::new(
        evdev_to_ghostty_key(event.raw_code),
        layout_char,
        event.utf8,
    )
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
        119 => Key::Pause,
        125 => Key::MetaLeft,
        126 => Key::MetaRight,
        127 => Key::ContextMenu,
        _ => Key::Unidentified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay_client_toolkit::seat::keyboard::Keysym;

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
        let k = key_input(event(48, Keysym::from_char('B'), Some("B")), true);
        assert_eq!(k.key, Key::KeyB);
        assert_eq!(k.utf8.as_deref(), Some("B"));
        assert_eq!(k.unshifted_codepoint, 'b' as u32);

        // Shift+1 -> '!' must keep the unshifted base codepoint ('1'), not '!'.
        let k = key_input(event(2, Keysym::from_char('!'), Some("!")), true);
        assert_eq!(k.key, Key::Digit1);
        assert_eq!(k.utf8.as_deref(), Some("!"));
        assert_eq!(k.unshifted_codepoint, '1' as u32);

        // The same physical key on a layout that puts another letter there.
        let k = key_input(event(48, Keysym::from_char('x'), Some("x")), false);
        assert_eq!(k.key, Key::KeyB);
        assert_eq!(k.unshifted_codepoint, 'x' as u32);

        // No keysym character: the US fallback for the physical key.
        let k = key_input(event(53, Keysym::NoSymbol, None), false);
        assert_eq!((k.key, k.unshifted_codepoint), (Key::Slash, '/' as u32));
        assert_eq!(evdev_to_ghostty_key(9999), Key::Unidentified);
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
