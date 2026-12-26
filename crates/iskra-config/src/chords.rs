//! Keys as the config writes them: `"ctrl+shift+r"`, `"page_up"`, and after the leader also a
//! bare character. A name the window can never match is an error here, not a dead binding.

/// Modifier flags for a configured key combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ModSpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

/// Key combination in the config (e.g. `ctrl+b`, `ctrl+shift+r`, `alt+left`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub mods: ModSpec,
    /// The key, by its name in [`KEY_NAMES`].
    pub key: &'static str,
}

impl KeyChord {
    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if self.mods.ctrl {
            parts.push("Ctrl");
        }
        if self.mods.alt {
            parts.push("Alt");
        }
        if self.mods.shift {
            parts.push("Shift");
        }
        if self.mods.logo {
            parts.push("Super");
        }
        let key_str = match self.key {
            "equal" => "=",
            "minus" => "-",
            "space" => "Space",
            "enter" => "Enter",
            "tab" => "Tab",
            "escape" => "Esc",
            "left" => "Left",
            "right" => "Right",
            "up" => "Up",
            "down" => "Down",
            other => other,
        };
        if parts.is_empty() {
            key_str.to_string()
        } else {
            format!("{}+{key_str}", parts.join("+"))
        }
    }
}

/// Every key a binding can name, with the other spellings it is known by. The window maps its
/// keys to the same names (`config_key_name` in `iskra-gui`).
pub const KEY_NAMES: &[(&str, &[&str])] = &[
    ("a", &[]),
    ("b", &[]),
    ("c", &[]),
    ("d", &[]),
    ("e", &[]),
    ("f", &[]),
    ("g", &[]),
    ("h", &[]),
    ("i", &[]),
    ("j", &[]),
    ("k", &[]),
    ("l", &[]),
    ("m", &[]),
    ("n", &[]),
    ("o", &[]),
    ("p", &[]),
    ("q", &[]),
    ("r", &[]),
    ("s", &[]),
    ("t", &[]),
    ("u", &[]),
    ("v", &[]),
    ("w", &[]),
    ("x", &[]),
    ("y", &[]),
    ("z", &[]),
    ("0", &[]),
    ("1", &[]),
    ("2", &[]),
    ("3", &[]),
    ("4", &[]),
    ("5", &[]),
    ("6", &[]),
    ("7", &[]),
    ("8", &[]),
    ("9", &[]),
    ("equal", &["=", "plus", "+", "equals"]),
    ("minus", &["-", "underscore"]),
    ("space", &[" ", "spc"]),
    ("enter", &["return", "cr"]),
    ("tab", &[]),
    ("escape", &["esc"]),
    ("backspace", &["bs"]),
    ("delete", &["del"]),
    ("insert", &[]),
    ("left", &["arrow_left", "arrowleft"]),
    ("right", &["arrow_right", "arrowright"]),
    ("up", &["arrow_up", "arrowup"]),
    ("down", &["arrow_down", "arrowdown"]),
    ("page_up", &["pageup", "pgup"]),
    ("page_down", &["pagedown", "pgdn"]),
    ("home", &[]),
    ("end", &[]),
    ("comma", &[","]),
    ("period", &["."]),
    ("slash", &["/"]),
    ("backslash", &["\\"]),
    ("semicolon", &[";"]),
    ("quote", &["'"]),
    ("bracket_left", &["["]),
    ("bracket_right", &["]"]),
    ("backquote", &["`"]),
    ("intl_backslash", &[]),
    ("print_screen", &[]),
    ("pause", &[]),
    ("menu", &[]),
    ("f1", &[]),
    ("f2", &[]),
    ("f3", &[]),
    ("f4", &[]),
    ("f5", &[]),
    ("f6", &[]),
    ("f7", &[]),
    ("f8", &[]),
    ("f9", &[]),
    ("f10", &[]),
    ("f11", &[]),
    ("f12", &[]),
    ("numpad_add", &["kp_add", "numpad+"]),
    ("numpad_subtract", &["kp_subtract", "numpad-"]),
    ("numpad_multiply", &[]),
    ("numpad_divide", &[]),
    ("numpad_decimal", &[]),
    ("numpad_0", &["kp_0", "numpad0"]),
    ("numpad_1", &[]),
    ("numpad_2", &[]),
    ("numpad_3", &[]),
    ("numpad_4", &[]),
    ("numpad_5", &[]),
    ("numpad_6", &[]),
    ("numpad_7", &[]),
    ("numpad_8", &[]),
    ("numpad_9", &[]),
];

/// The name in [`KEY_NAMES`] of the key spelled `token`, in any case.
fn key_name(token: &str) -> Option<&'static str> {
    let is = |name: &&str| name.eq_ignore_ascii_case(token);
    KEY_NAMES
        .iter()
        .find(|(name, others)| is(name) || others.iter().any(is))
        .map(|(name, _)| *name)
}

/// Parse a chord string such as `"ctrl+b"`, `"ctrl+shift+r"`, `"alt+left"`, `"ctrl+="`.
pub fn parse_key_chord(spec: &str) -> Result<KeyChord, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty key binding".to_string());
    }
    // `+` separates, and may also be the end of the key: `+`, `ctrl++`, `ctrl+numpad+`.
    let body = trimmed.strip_suffix('+').unwrap_or(trimmed);
    let (mod_part, key) = match body.rfind('+') {
        Some(i) => (Some(&trimmed[..i]), trimmed[i + 1..].trim()),
        None => (None, trimmed),
    };
    let mut mods = ModSpec::default();
    for part in mod_part.into_iter().flat_map(|mods| mods.split('+')) {
        match part.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "c" => mods.ctrl = true,
            "alt" | "meta" | "m" => mods.alt = true,
            "shift" | "s" => mods.shift = true,
            "super" | "logo" | "win" | "cmd" => mods.logo = true,
            "" => return Err(format!("invalid key binding `{spec}`")),
            _ => return Err(format!("unknown modifier `{part}` in `{spec}`")),
        }
    }
    let key = key_name(key).ok_or_else(|| {
        format!("unknown key `{key}` in `{spec}` (docs/keybindings.md lists the key names)")
    })?;
    Ok(KeyChord { mods, key })
}

/// What to press after the leader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaderKey {
    /// The character typed, whatever key types it: `c`, `C`, `%`.
    Typed(char),
    /// A named key or a chord: `left`, `ctrl+x`.
    Chord(KeyChord),
}

impl LeaderKey {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut chars = spec.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) => Ok(Self::Typed(ch)),
            _ => parse_key_chord(spec).map(Self::Chord),
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Typed(' ') => "Space".to_string(),
            Self::Typed(ch) => ch.to_string(),
            Self::Chord(chord) => chord.display_label(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chord_takes_plus_as_a_separator_and_as_a_key() {
        let chord = |spec: &str| {
            let c = parse_key_chord(spec).unwrap();
            (c.mods.ctrl, c.mods.shift, c.key)
        };
        assert_eq!(chord("ctrl+shift+r"), (true, true, "r"));
        assert_eq!(chord(" Ctrl + Shift + R "), (true, true, "r"));
        assert_eq!(chord("+"), (false, false, "equal"));
        assert_eq!(chord("ctrl++"), (true, false, "equal"));
        assert_eq!(chord("ctrl+shift++"), (true, true, "equal"));
        assert_eq!(chord("numpad+"), (false, false, "numpad_add"));
        assert_eq!(chord("ctrl+numpad+"), (true, false, "numpad_add"));
        assert_eq!(chord("ctrl+PgUp"), (true, false, "page_up"));
        for bad in [
            "",
            "ctrl+",
            "ctrl+ctrll+x",
            "++",
            "+x",
            "ctrl++x",
            "f13",
            "ctrl+ł",
        ] {
            assert!(parse_key_chord(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn after_the_leader_one_character_is_what_is_typed_and_a_name_is_a_key() {
        let key = |spec: &str| LeaderKey::parse(spec).unwrap();
        assert_eq!(key("C"), LeaderKey::Typed('C'));
        assert_eq!(key("+"), LeaderKey::Typed('+'));
        assert_eq!(key("ł"), LeaderKey::Typed('ł'));
        assert_eq!(
            key("esc"),
            LeaderKey::Chord(parse_key_chord("escape").unwrap())
        );
        assert_eq!(key("ctrl+x").display_label(), "Ctrl+x");
        assert!(LeaderKey::parse("ctlr+x").is_err());
        assert!(LeaderKey::parse("leftt").is_err());
    }
}
