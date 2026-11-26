//! Translation from Wayland/XKB keyboard events to `iskra-vt` `KeyInput`.

use iskra_vt::{Key, KeyAction, KeyInput, Mods};
use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keysym, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAction {
    ToggleOverlay,
    PasteClipboard,
    ScrollUp(isize),
    ScrollDown(isize),
}

pub fn check_local_action(event: &KeyEvent, mods: &Modifiers) -> Option<LocalAction> {
    if mods.ctrl && mods.shift && !mods.alt && !mods.logo {
        match evdev_to_ghostty_key(event.raw_code) {
            Key::KeyO => return Some(LocalAction::ToggleOverlay),
            Key::KeyV => return Some(LocalAction::PasteClipboard),
            _ => {}
        }
    }
    if mods.shift && !mods.ctrl && !mods.alt && !mods.logo {
        match evdev_to_ghostty_key(event.raw_code) {
            Key::PageUp => return Some(LocalAction::ScrollUp(-10)),
            Key::PageDown => return Some(LocalAction::ScrollDown(10)),
            _ => {}
        }
    }
    None
}

pub fn translate_mods(m: &Modifiers) -> Mods {
    let mut out = Mods::default();
    if m.shift {
        out = out.union(Mods::SHIFT);
    }
    if m.ctrl {
        out = out.union(Mods::CTRL);
    }
    if m.alt {
        out = out.union(Mods::ALT);
    }
    if m.logo {
        out = out.union(Mods::SUPER);
    }
    if m.caps_lock {
        out = out.union(Mods::CAPS_LOCK);
    }
    if m.num_lock {
        out = out.union(Mods::NUM_LOCK);
    }
    out
}

/// Build a `KeyInput` suitable for `iskra_vt::Terminal::encode_key`.
///
/// Important detail for `libghostty-vt`:
/// - `utf8` must NOT contain C0 control characters (`U+0000..=U+001F` or `U+007F`).
/// - Printable UTF-8 produced by AltGr / dead keys (e.g. Polish `ą ć ę ł ń ó ś ź ż`)
///   passes straight through in `utf8` while `mods` reflects Alt/Shift state.
pub fn to_key_input<'a>(event: &'a KeyEvent, mods: &Modifiers, action: KeyAction) -> KeyInput<'a> {
    let key = evdev_to_ghostty_key(event.raw_code);
    let ghostty_mods = translate_mods(mods);

    let utf8 = event.utf8.as_deref().filter(|s| is_valid_ghostty_utf8(s));

    // When Ctrl or Alt (left Alt) is held without AltGr producing a non-ASCII character,
    // strip control text so libghostty-vt encodes from physical/unshifted key + mods.
    let utf8 = if mods.ctrl { None } else { utf8 };

    // If Shift (or AltGr) produced text, mark Shift as consumed so Kitty/legacy
    // encoders don't double-apply Shift on printable characters.
    let mut consumed_mods = Mods::default();
    if utf8.is_some() && mods.shift && !mods.ctrl && !mods.alt {
        consumed_mods = consumed_mods.union(Mods::SHIFT);
    }

    let unshifted_codepoint = keysym_to_unshifted_codepoint(event.keysym, key);

    KeyInput {
        action,
        key,
        mods: ghostty_mods,
        consumed_mods,
        composing: false,
        utf8,
        unshifted_codepoint,
    }
}

fn is_valid_ghostty_utf8(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| !matches!(c as u32, 0x00..=0x1F | 0x7F))
}

fn keysym_to_unshifted_codepoint(keysym: Keysym, key: Key) -> u32 {
    if let Some(ch) = keysym.key_char() {
        let lower = ch.to_lowercase().next().unwrap_or(ch);
        let cp = lower as u32;
        if cp >= 0x20 && cp != 0x7F {
            return cp;
        }
    }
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

/// Map Linux evdev keycodes (as delivered in Wayland `wl_keyboard::key`, before +8 XKB offset)
/// to W3C / `GhosttyKey` physical key codes.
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
