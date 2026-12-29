//! Which key a held key repeats, and when.
//!
//! SCTK can repeat keys by itself, but then it feeds the held key to the Compose sequence once more
//! on every change of the modifiers. Letting go of Shift before a dead key ended the accent.
//!
//! From version 10 of `wl_seat` the compositor may send the repeats, as GNOME does. It then gives
//! a rate of 0, and SCTK leaves the text out of the events it makes of them.

use std::time::Duration;

use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keysym, RepeatInfo};

use super::keys::has_function;

pub struct KeyRepeat {
    info: RepeatInfo,
    held: Option<KeyEvent>,
}

impl Default for KeyRepeat {
    fn default() -> Self {
        Self {
            // Until the compositor says.
            info: RepeatInfo::Disable,
            held: None,
        }
    }
}

impl KeyRepeat {
    pub fn set_info(&mut self, info: RepeatInfo) {
        self.info = info;
    }

    /// A key went down. How long until it is to be repeated here, if it is. A modifier leaves the
    /// key held before it alone.
    pub fn press(&mut self, event: &KeyEvent) -> Option<Duration> {
        if event.keysym.is_modifier_key() || event.keysym == Keysym::NoSymbol {
            return None;
        }
        self.held = Some(event.clone());
        let RepeatInfo::Repeat { delay, .. } = self.info else {
            return None;
        };
        Some(Duration::from_millis(delay.into()))
    }

    pub fn release(&mut self, raw_code: u32) {
        self.held.take_if(|held| held.raw_code == raw_code);
    }

    /// Other modifiers are held now. What a key types with them is not known, so one that types
    /// text stops.
    pub fn modifiers_changed(&mut self) {
        self.held.take_if(|held| !has_function(held.keysym));
    }

    pub fn stop(&mut self) {
        self.held = None;
    }

    /// The press that the compositor repeats with `raw_code`, text included. `None` when that key is
    /// not the held one.
    pub fn repeated(&self, raw_code: u32) -> Option<KeyEvent> {
        self.held.clone().filter(|held| held.raw_code == raw_code)
    }

    /// The repeated key now, and how long until the next time. `None` when nothing is held.
    pub fn tick(&self) -> Option<(KeyEvent, Duration)> {
        let RepeatInfo::Repeat { rate, .. } = self.info else {
            return None;
        };
        let gap = Duration::from_secs(1) / rate.get();
        Some((self.held.clone()?, gap))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;

    fn key(raw_code: u32, keysym: Keysym) -> KeyEvent {
        KeyEvent {
            time: 0,
            raw_code,
            keysym,
            utf8: keysym.key_char().map(String::from),
        }
    }

    #[test]
    fn a_held_key_repeats_until_it_is_released_or_types_something_else() {
        let mut repeat = KeyRepeat::default();
        let (a, down) = (key(30, Keysym::from_char('a')), key(108, Keysym::Down));
        assert_eq!(repeat.press(&a), None, "no repeat info yet");
        repeat.set_info(RepeatInfo::Repeat {
            rate: NonZeroU32::new(25).unwrap(),
            delay: 600,
        });
        let held = |repeat: &KeyRepeat| repeat.tick().map(|(held, _)| held.raw_code);

        assert_eq!(repeat.press(&a), Some(Duration::from_millis(600)));
        let gap = repeat.tick().map(|(_, gap)| gap);
        assert_eq!(
            (held(&repeat), gap),
            (Some(30), Some(Duration::from_millis(40)))
        );
        // A modifier is not repeated; with it the letter would be another one.
        assert_eq!(repeat.press(&key(42, Keysym::Shift_L)), None);
        assert_eq!(held(&repeat), Some(30));
        repeat.modifiers_changed();
        assert_eq!(held(&repeat), None);

        repeat.press(&down);
        repeat.modifiers_changed();
        assert_eq!(held(&repeat), Some(108), "an arrow goes on");
        repeat.release(30);
        assert_eq!(held(&repeat), Some(108), "another key");
        repeat.press(&a);
        repeat.release(108);
        assert_eq!(held(&repeat), Some(30), "the last one pressed");
        repeat.release(30);
        assert_eq!(held(&repeat), None);
    }

    #[test]
    fn a_repeat_of_the_compositor_types_what_the_press_did() {
        let mut repeat = KeyRepeat::default();
        repeat.set_info(RepeatInfo::Disable);
        let text = |repeat: &KeyRepeat, raw_code| repeat.repeated(raw_code).and_then(|e| e.utf8);

        assert_eq!(repeat.press(&key(30, Keysym::from_char('a'))), None);
        assert!(repeat.tick().is_none(), "not repeated here as well");
        assert_eq!(text(&repeat, 30).as_deref(), Some("a"));
        assert_eq!(text(&repeat, 48), None, "another key");
        repeat.modifiers_changed();
        assert_eq!(text(&repeat, 30), None, "it would type something else");

        repeat.press(&key(30, Keysym::from_char('a')));
        repeat.release(30);
        assert_eq!(text(&repeat, 30), None);
    }
}
