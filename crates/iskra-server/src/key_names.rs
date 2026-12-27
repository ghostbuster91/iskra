//! The tmux names of keys, as `iskra send-keys` takes them.

use iskra_vt::{Key, KeyAction, KeyInput, Mods};

/// A key and the modifiers held with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedKey {
    key: Key,
    mods: Mods,
    /// What the key types, before Ctrl or Alt change it.
    text: Option<String>,
    unshifted: u32,
}

impl NamedKey {
    /// `Enter`, `Up`, `C-c`, `M-Enter`, `C-M-x`, `S-Tab`. `None` for anything else, a character
    /// without a modifier included: that is text.
    pub fn parse(name: &str) -> Option<Self> {
        let mut mods = Mods::default();
        let mut rest = name;
        while let Some((held, after)) = modifier(rest) {
            mods = mods.union(held);
            rest = after;
        }
        if let Some((key, more)) = special(rest) {
            let space = key == Key::Space;
            return Some(Self {
                key,
                mods: mods.union(more),
                text: space.then(|| " ".to_string()),
                unshifted: if space { ' ' as u32 } else { 0 },
            });
        }
        let mut chars = rest.chars();
        let c = chars.next().filter(|_| chars.next().is_none())?;
        if mods == Mods::default() {
            return None;
        }
        // `C-C` is Ctrl+c, as in tmux. In `M-X` the capital says Shift.
        let ctrl = mods.contains(Mods::CTRL);
        let lower = c.to_ascii_lowercase();
        if c.is_ascii_uppercase() && !ctrl {
            mods = mods.union(Mods::SHIFT);
        }
        let shifted = mods.contains(Mods::SHIFT) && !ctrl;
        let typed = if shifted {
            c.to_ascii_uppercase()
        } else {
            lower
        };
        Some(Self {
            key: key_of(lower),
            mods,
            text: Some(typed.to_string()),
            unshifted: lower as u32,
        })
    }

    pub fn input(&self, action: KeyAction) -> KeyInput<'_> {
        let only_shift = self.mods == Mods::SHIFT && self.text.is_some();
        KeyInput {
            action,
            key: self.key,
            mods: self.mods,
            consumed_mods: if only_shift {
                Mods::SHIFT
            } else {
                Mods::default()
            },
            composing: false,
            utf8: self.text.as_deref(),
            unshifted_codepoint: self.unshifted,
        }
    }
}

fn modifier(name: &str) -> Option<(Mods, &str)> {
    let (held, after) = name.split_once('-')?;
    let held = match held {
        "C" | "c" => Mods::CTRL,
        "M" | "m" => Mods::ALT,
        "S" | "s" => Mods::SHIFT,
        _ => return None,
    };
    (!after.is_empty()).then_some((held, after))
}

fn special(name: &str) -> Option<(Key, Mods)> {
    let key = match name {
        "Enter" | "Return" | "CR" => Key::Enter,
        "Tab" => Key::Tab,
        "BTab" => return Some((Key::Tab, Mods::SHIFT)),
        "Escape" | "Esc" => Key::Escape,
        "BSpace" | "Backspace" => Key::Backspace,
        "Space" => Key::Space,
        "Up" => Key::ArrowUp,
        "Down" => Key::ArrowDown,
        "Right" => Key::ArrowRight,
        "Left" => Key::ArrowLeft,
        "Home" => Key::Home,
        "End" => Key::End,
        "DC" | "Delete" => Key::Delete,
        "IC" | "Insert" => Key::Insert,
        "PPage" | "PageUp" => Key::PageUp,
        "NPage" | "PageDown" => Key::PageDown,
        _ => {
            let n: i32 = name.strip_prefix('F')?.parse().ok()?;
            if !(1..=12).contains(&n) {
                return None;
            }
            Key::from_i32(Key::F1 as i32 + n - 1)
        }
    };
    Some((key, Mods::default()))
}

/// The key a US keyboard types `c` with.
fn key_of(c: char) -> Key {
    match c {
        'a'..='z' => Key::from_i32(Key::KeyA as i32 + (c as i32 - 'a' as i32)),
        '0'..='9' => Key::from_i32(Key::Digit0 as i32 + (c as i32 - '0' as i32)),
        '[' => Key::BracketLeft,
        ']' => Key::BracketRight,
        '\\' => Key::Backslash,
        '/' => Key::Slash,
        '-' => Key::Minus,
        '=' => Key::Equal,
        ',' => Key::Comma,
        '.' => Key::Period,
        ';' => Key::Semicolon,
        '\'' => Key::Quote,
        '`' => Key::Backquote,
        _ => Key::Unidentified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_vt::Terminal;

    fn typed(term: &mut Terminal, name: &str) -> Vec<u8> {
        let key = NamedKey::parse(name).unwrap_or_else(|| panic!("{name}"));
        term.encode_key(&key.input(KeyAction::Press))
    }

    #[test]
    fn keys_reach_a_program_in_the_encoding_it_asked_for() {
        let mut term = Terminal::new(80, 24, 10, 20).expect("terminal init");
        for (name, bytes) in [
            ("Enter", &b"\r"[..]),
            ("Tab", b"\t"),
            ("BTab", b"\x1b[Z"),
            ("S-Tab", b"\x1b[Z"),
            ("Esc", b"\x1b"),
            ("BSpace", b"\x7f"),
            ("Space", b" "),
            ("Up", b"\x1b[A"),
            ("Home", b"\x1b[H"),
            ("Delete", b"\x1b[3~"),
            ("PageUp", b"\x1b[5~"),
            ("F1", b"\x1bOP"),
            ("F12", b"\x1b[24~"),
            ("C-c", b"\x03"),
            ("C-C", b"\x03"),
            ("c-d", b"\x04"),
            ("C-[", b"\x1b"),
            ("C-]", b"\x1d"),
            ("C-i", b"\t"),
            ("C-Space", b"\0"),
            ("M-x", b"\x1bx"),
            ("M-X", b"\x1bX"),
            ("M-Enter", b"\x1b\r"),
            ("C-M-x", b"\x1b\x18"),
            ("C-Up", b"\x1b[1;5A"),
        ] {
            assert_eq!(
                String::from_utf8_lossy(&typed(&mut term, name)),
                String::from_utf8_lossy(bytes),
                "{name}"
            );
        }
        // Application cursor keys, as a program that uses ncurses asks for.
        term.vt_write(b"\x1b[?1h");
        assert_eq!(typed(&mut term, "Up"), b"\x1bOA");
        assert_eq!(typed(&mut term, "End"), b"\x1bOF");
        // The Kitty keyboard protocol.
        term.vt_write(b"\x1b[?1l\x1b[>1u");
        assert_eq!(typed(&mut term, "Esc"), b"\x1b[27u");
        assert_eq!(typed(&mut term, "C-c"), b"\x1b[99;5u");
    }

    #[test]
    fn anything_else_is_text() {
        for text in [
            "hello", "q", "C-", "M-foo", "F0", "F13", "Fun", "-", "", "a-b",
        ] {
            assert_eq!(NamedKey::parse(text), None, "{text}");
        }
    }
}
