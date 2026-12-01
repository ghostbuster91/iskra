//! Translation from Wayland/XKB keyboard events to `iskra-proto` `WireKeyEvent`
//! plus tmux-compatible `Ctrl+b` leader keybind dispatch.

use std::collections::HashSet;

use iskra_config::{ConfigAction, KeyChord, KeysConfig, ModSpec, parse_key_chord};
use iskra_proto::{Direction, SplitAxis, WireKeyAction, WireKeyEvent};

use crate::agent_cli::AgentCliKind;
use iskra_vt::{Key, Mods};
use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keysym, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAction {
    ToggleOverlay,
    CopySelection,
    PasteClipboard,
    Detach,
    ScrollUp(isize),
    ScrollDown(isize),
    JumpPrompt(isize),
    YankLastOutput,
    SelectLastOutput,
    NewTab,
    NextTab,
    PrevTab,
    SelectTab {
        index: usize,
        create_if_missing: bool,
    },
    StartRenameTab,
    Split(SplitAxis),
    ClosePane,
    ToggleZoom,
    FocusDir(Direction),
    ResizeDir(Direction),
    TogglePopup,
    FontIncrease,
    FontDecrease,
    FontReset,
    ReloadConfig,
    EnterCopyMode,
    StartFlash,
    StartSearch,
    StartHints,
    ToggleSidebar,
    FocusSidebar,
    /// Focus the next agent that needs the user (`waiting` > `error` > `done`).
    NextAttention,
    /// Send the focused pane's last OSC 133 command output to an agent pane.
    SendLastOutputToAgent,
    /// Run an agent interop action (fork / fork into worktree / review / hand off) on the
    /// focused pane through the `iskra` CLI (Slice 8F).
    AgentCli(AgentCliKind),
    SessionSwitcher,
    CommandPalette,
    CloseTab,
    SwapPane(Direction),
    /// Label the panes of the active tab and swap the focused pane with the picked one.
    SwapPick,
    /// Rebalance the active tab's splits to equal sizes.
    Equalize,
}

fn config_action_to_local(act: ConfigAction) -> Option<LocalAction> {
    match act {
        ConfigAction::None => None,
        ConfigAction::ToggleOverlay => Some(LocalAction::ToggleOverlay),
        ConfigAction::CopySelection => Some(LocalAction::CopySelection),
        ConfigAction::PasteClipboard => Some(LocalAction::PasteClipboard),
        ConfigAction::Detach => Some(LocalAction::Detach),
        ConfigAction::ScrollUp(d) => Some(LocalAction::ScrollUp(d)),
        ConfigAction::ScrollDown(d) => Some(LocalAction::ScrollDown(d)),
        ConfigAction::JumpPrompt(d) => Some(LocalAction::JumpPrompt(d)),
        ConfigAction::YankLastOutput => Some(LocalAction::YankLastOutput),
        ConfigAction::SelectLastOutput => Some(LocalAction::SelectLastOutput),
        ConfigAction::NewTab => Some(LocalAction::NewTab),
        ConfigAction::NextTab => Some(LocalAction::NextTab),
        ConfigAction::PrevTab => Some(LocalAction::PrevTab),
        ConfigAction::SelectTab {
            index,
            create_if_missing,
        } => Some(LocalAction::SelectTab {
            index,
            create_if_missing,
        }),
        ConfigAction::StartRenameTab => Some(LocalAction::StartRenameTab),
        ConfigAction::Split(axis) => Some(LocalAction::Split(axis)),
        ConfigAction::ClosePane => Some(LocalAction::ClosePane),
        ConfigAction::ToggleZoom => Some(LocalAction::ToggleZoom),
        ConfigAction::FocusDir(dir) => Some(LocalAction::FocusDir(dir)),
        ConfigAction::ResizeDir(dir) => Some(LocalAction::ResizeDir(dir)),
        ConfigAction::TogglePopup => Some(LocalAction::TogglePopup),
        ConfigAction::FontIncrease => Some(LocalAction::FontIncrease),
        ConfigAction::FontDecrease => Some(LocalAction::FontDecrease),
        ConfigAction::FontReset => Some(LocalAction::FontReset),
        ConfigAction::ReloadConfig => Some(LocalAction::ReloadConfig),
        ConfigAction::EnterCopyMode => Some(LocalAction::EnterCopyMode),
        ConfigAction::StartFlash => Some(LocalAction::StartFlash),
        ConfigAction::StartSearch => Some(LocalAction::StartSearch),
        ConfigAction::StartHints => Some(LocalAction::StartHints),
        ConfigAction::ToggleSidebar => Some(LocalAction::ToggleSidebar),
        ConfigAction::FocusSidebar => Some(LocalAction::FocusSidebar),
        ConfigAction::NextAttention => Some(LocalAction::NextAttention),
        ConfigAction::SendLastOutputToAgent => Some(LocalAction::SendLastOutputToAgent),
        ConfigAction::ForkAgent => Some(LocalAction::AgentCli(AgentCliKind::Fork)),
        ConfigAction::ForkAgentWorktree => Some(LocalAction::AgentCli(AgentCliKind::ForkWorktree)),
        ConfigAction::ReviewAgentCross => Some(LocalAction::AgentCli(AgentCliKind::Review)),
        ConfigAction::HandoffAgent => Some(LocalAction::AgentCli(AgentCliKind::Handoff)),
        ConfigAction::FinishWorktree => Some(LocalAction::AgentCli(AgentCliKind::FinishWorktree)),
        ConfigAction::SessionSwitcher => Some(LocalAction::SessionSwitcher),
        ConfigAction::CommandPalette => Some(LocalAction::CommandPalette),
        ConfigAction::CloseTab => Some(LocalAction::CloseTab),
        ConfigAction::SwapPane(dir) => Some(LocalAction::SwapPane(dir)),
        ConfigAction::SwapPick => Some(LocalAction::SwapPick),
        ConfigAction::Equalize => Some(LocalAction::Equalize),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyDisposition {
    /// Forward the key event to `iskra-server` / focused PTY.
    Forward,
    /// Execute a local GUI / multiplexer action.
    Action(LocalAction),
    /// Event was consumed internally (e.g. entering/exiting leader mode or swallowed release).
    /// `redraw` indicates whether UI chrome (such as the `PREFIX` indicator) changed.
    Consumed { redraw: bool },
}

/// Stateful configurable tmux-style prefix/leader dispatcher (default `Ctrl+b`).
#[derive(Debug)]
pub struct KeyDispatcher {
    config: KeysConfig,
    leader_active: bool,
    swallow_releases: HashSet<u32>,
}

impl Default for KeyDispatcher {
    fn default() -> Self {
        Self::with_config(KeysConfig::default())
    }
}

impl KeyDispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_config(config: KeysConfig) -> Self {
        Self {
            config,
            leader_active: false,
            swallow_releases: HashSet::new(),
        }
    }

    pub fn set_config(&mut self, config: KeysConfig) {
        self.config = config;
        if self.config.leader.is_none() {
            self.leader_active = false;
        }
    }

    pub fn leader_label(&self) -> String {
        match &self.config.leader {
            Some(chord) => chord.display_label(),
            None => "disabled".to_string(),
        }
    }

    pub fn is_leader_active(&self) -> bool {
        self.leader_active
    }

    pub fn cancel_leader(&mut self) -> bool {
        std::mem::replace(&mut self.leader_active, false)
    }

    /// Ignore the matching key-release event for `raw_code` (used when exiting modal overlays
    /// so Kitty `REPORT_EVENTS` apps never see a stray key-up for `q`/`Esc`/`y`).
    pub fn swallow_release(&mut self, raw_code: u32) {
        self.swallow_releases.insert(raw_code);
    }

    /// Clear any pending swallowed key-release for `raw_code` (used when a modal consumes
    /// the release of the key that opened it).
    pub fn clear_swallowed_release(&mut self, raw_code: u32) {
        self.swallow_releases.remove(&raw_code);
    }

    /// Returns `true` when a key press should dismiss the modal help / diagnostic overlay.
    pub fn should_dismiss_overlay(&self, event: &KeyEvent, mods: &Modifiers) -> bool {
        let key = evdev_to_ghostty_key(event.raw_code);
        if is_modifier_key(key) {
            return false;
        }
        if matches!(
            key,
            Key::Escape | Key::Enter | Key::NumpadEnter | Key::Space
        ) {
            return true;
        }
        if key == Key::KeyQ && !mods.alt && !mods.logo {
            return true;
        }
        if matches!(key, Key::KeyC | Key::KeyG) && mods.ctrl && !mods.alt && !mods.logo {
            return true;
        }
        if !mods.ctrl
            && !mods.alt
            && !mods.logo
            && (event.utf8.as_deref() == Some("?") || (key == Key::Slash && mods.shift))
        {
            return true;
        }
        if key == Key::KeyO && !mods.alt && !mods.logo && (!mods.ctrl || mods.shift) {
            return true;
        }
        if match_custom_direct(&self.config.direct, key, mods) == Some(ConfigAction::ToggleOverlay)
        {
            return true;
        }
        if match_custom_leader(
            &self.config.leader_bindings,
            key,
            event.utf8.as_deref(),
            mods,
        ) == Some(ConfigAction::ToggleOverlay)
        {
            return true;
        }
        false
    }

    fn is_leader_trigger(&self, key: Key, mods: &Modifiers) -> bool {
        self.config
            .leader
            .as_ref()
            .is_some_and(|chord| matches_chord(chord, key, mods))
    }

    /// Classify an incoming keyboard event (`Press`, `Repeat`, or `Release`).
    pub fn process(
        &mut self,
        event: &KeyEvent,
        mods: &Modifiers,
        action: WireKeyAction,
    ) -> KeyDisposition {
        let key = evdev_to_ghostty_key(event.raw_code);

        if action == WireKeyAction::Release {
            if self.swallow_releases.remove(&event.raw_code) {
                return KeyDisposition::Consumed { redraw: false };
            }
            if self.leader_active && is_modifier_key(key) {
                return KeyDisposition::Consumed { redraw: false };
            }
            return KeyDisposition::Forward;
        }

        // Leader mode (prefix key already pressed).
        if self.leader_active {
            if is_modifier_key(key) {
                // Do not cancel prefix mode when pressing Shift/Ctrl/Alt for `%`, `"`, `Ctrl+Arrows`, etc.
                return KeyDisposition::Consumed { redraw: false };
            }

            if action == WireKeyAction::Repeat {
                return KeyDisposition::Consumed { redraw: false };
            }

            // Leader pressed twice sends the literal prefix key to the PTY (`tmux send-prefix`).
            if self.is_leader_trigger(key, mods) {
                self.leader_active = false;
                return KeyDisposition::Forward;
            }

            self.leader_active = false;
            self.swallow_releases.insert(event.raw_code);

            if key == Key::Escape {
                return KeyDisposition::Consumed { redraw: true };
            }

            // User-configured post-leader overrides take precedence.
            if let Some(cfg_act) = match_custom_leader(
                &self.config.leader_bindings,
                key,
                event.utf8.as_deref(),
                mods,
            ) {
                return match config_action_to_local(cfg_act) {
                    Some(local) => KeyDisposition::Action(local),
                    None => KeyDisposition::Consumed { redraw: true },
                };
            }

            if let Some(local) = match_leader_action(key, event.utf8.as_deref(), mods) {
                return KeyDisposition::Action(local);
            }

            // Unbound key cancels leader mode cleanly without leaking into the PTY.
            return KeyDisposition::Consumed { redraw: true };
        }

        // Enter leader mode on prefix press.
        if action == WireKeyAction::Press && self.is_leader_trigger(key, mods) {
            self.leader_active = true;
            self.swallow_releases.insert(event.raw_code);
            return KeyDisposition::Consumed { redraw: true };
        }

        // User-configured direct overrides (including `"none"` to unbind defaults).
        if let Some(cfg_act) = match_custom_direct(&self.config.direct, key, mods) {
            return match config_action_to_local(cfg_act) {
                Some(local) => {
                    self.swallow_releases.insert(event.raw_code);
                    KeyDisposition::Action(local)
                }
                None => KeyDisposition::Forward,
            };
        }

        // Built-in direct bindings (tab jump `Alt+1..0`, clipboard, font zoom, reload, overlay).
        if let Some(local) = check_direct_action(key, mods) {
            self.swallow_releases.insert(event.raw_code);
            return KeyDisposition::Action(local);
        }

        KeyDisposition::Forward
    }
}

fn mods_match(spec: ModSpec, mods: &Modifiers) -> bool {
    spec.ctrl == mods.ctrl
        && spec.alt == mods.alt
        && spec.shift == mods.shift
        && spec.logo == mods.logo
}

fn matches_chord(chord: &KeyChord, key: Key, mods: &Modifiers) -> bool {
    mods_match(chord.mods, mods) && key_to_config_token(key) == Some(chord.key.as_str())
}

fn match_custom_direct(
    bindings: &[(KeyChord, ConfigAction)],
    key: Key,
    mods: &Modifiers,
) -> Option<ConfigAction> {
    bindings
        .iter()
        .rev()
        .find(|(chord, _)| matches_chord(chord, key, mods))
        .map(|(_, act)| *act)
}

fn match_custom_leader(
    bindings: &[(String, ConfigAction)],
    key: Key,
    utf8: Option<&str>,
    mods: &Modifiers,
) -> Option<ConfigAction> {
    let key_tok = key_to_config_token(key);
    for (spec, act) in bindings.iter().rev() {
        if spec.contains('+') {
            if let Ok(chord) = parse_key_chord(spec)
                && matches_chord(&chord, key, mods)
            {
                return Some(*act);
            }
        } else if let Some(text) = utf8
            && text == spec
            && !mods.ctrl
            && !mods.alt
            && !mods.logo
        {
            return Some(*act);
        } else if !mods.ctrl
            && !mods.alt
            && !mods.logo
            && !mods.shift
            && key_tok.is_some_and(|t| t.eq_ignore_ascii_case(spec))
        {
            return Some(*act);
        }
    }
    None
}

fn key_to_config_token(key: Key) -> Option<&'static str> {
    Some(match key {
        Key::KeyA => "a",
        Key::KeyB => "b",
        Key::KeyC => "c",
        Key::KeyD => "d",
        Key::KeyE => "e",
        Key::KeyF => "f",
        Key::KeyG => "g",
        Key::KeyH => "h",
        Key::KeyI => "i",
        Key::KeyJ => "j",
        Key::KeyK => "k",
        Key::KeyL => "l",
        Key::KeyM => "m",
        Key::KeyN => "n",
        Key::KeyO => "o",
        Key::KeyP => "p",
        Key::KeyQ => "q",
        Key::KeyR => "r",
        Key::KeyS => "s",
        Key::KeyT => "t",
        Key::KeyU => "u",
        Key::KeyV => "v",
        Key::KeyW => "w",
        Key::KeyX => "x",
        Key::KeyY => "y",
        Key::KeyZ => "z",
        Key::Digit0 => "0",
        Key::Digit1 => "1",
        Key::Digit2 => "2",
        Key::Digit3 => "3",
        Key::Digit4 => "4",
        Key::Digit5 => "5",
        Key::Digit6 => "6",
        Key::Digit7 => "7",
        Key::Digit8 => "8",
        Key::Digit9 => "9",
        Key::Equal => "equal",
        Key::Minus => "minus",
        Key::Space => "space",
        Key::Enter | Key::NumpadEnter => "enter",
        Key::Tab => "tab",
        Key::Escape => "escape",
        Key::Backspace => "backspace",
        Key::Delete => "delete",
        Key::ArrowLeft => "left",
        Key::ArrowRight => "right",
        Key::ArrowUp => "up",
        Key::ArrowDown => "down",
        Key::PageUp => "page_up",
        Key::PageDown => "page_down",
        Key::Home => "home",
        Key::End => "end",
        Key::Comma => "comma",
        Key::Period => "period",
        Key::Slash => "slash",
        Key::Backslash => "backslash",
        Key::Semicolon => "semicolon",
        Key::Quote => "quote",
        Key::BracketLeft => "bracket_left",
        Key::BracketRight => "bracket_right",
        Key::Backquote => "backquote",
        Key::F1 => "f1",
        Key::F2 => "f2",
        Key::F3 => "f3",
        Key::F4 => "f4",
        Key::F5 => "f5",
        Key::F6 => "f6",
        Key::F7 => "f7",
        Key::F8 => "f8",
        Key::F9 => "f9",
        Key::F10 => "f10",
        Key::F11 => "f11",
        Key::F12 => "f12",
        Key::NumpadAdd => "numpad_add",
        Key::NumpadSubtract => "numpad_subtract",
        Key::Numpad0 => "numpad_0",
        _ => return None,
    })
}

pub fn is_modifier_key(key: Key) -> bool {
    matches!(
        key,
        Key::ShiftLeft
            | Key::ShiftRight
            | Key::ControlLeft
            | Key::ControlRight
            | Key::AltLeft
            | Key::AltRight
            | Key::MetaLeft
            | Key::MetaRight
            | Key::CapsLock
            | Key::NumLock
    )
}

fn match_leader_action(key: Key, utf8: Option<&str>, mods: &Modifiers) -> Option<LocalAction> {
    // Resize with `Ctrl+Arrows` or `Alt+Arrows` after `Ctrl+b`.
    if mods.ctrl || mods.alt {
        return match key {
            Key::ArrowLeft => Some(LocalAction::ResizeDir(Direction::Left)),
            Key::ArrowRight => Some(LocalAction::ResizeDir(Direction::Right)),
            Key::ArrowUp => Some(LocalAction::ResizeDir(Direction::Up)),
            Key::ArrowDown => Some(LocalAction::ResizeDir(Direction::Down)),
            _ => None,
        };
    }

    // Arrows after `Ctrl+b` move pane focus.
    match key {
        Key::ArrowLeft => return Some(LocalAction::FocusDir(Direction::Left)),
        Key::ArrowRight => return Some(LocalAction::FocusDir(Direction::Right)),
        Key::ArrowUp => return Some(LocalAction::FocusDir(Direction::Up)),
        Key::ArrowDown => return Some(LocalAction::FocusDir(Direction::Down)),
        _ => {}
    }

    // Character-level tmux bindings (layout-aware via `utf8`).
    if let Some(text) = utf8 {
        match text {
            "%" | "|" | "\\" => return Some(LocalAction::Split(SplitAxis::Horizontal)),
            "\"" | "-" => return Some(LocalAction::Split(SplitAxis::Vertical)),
            "c" => return Some(LocalAction::NewTab),
            "n" => return Some(LocalAction::NextTab),
            "p" => return Some(LocalAction::PrevTab),
            "x" => return Some(LocalAction::ClosePane),
            "z" => return Some(LocalAction::ToggleZoom),
            "," => return Some(LocalAction::StartRenameTab),
            "d" => return Some(LocalAction::Detach),
            "r" => return Some(LocalAction::ReloadConfig),
            "[" => return Some(LocalAction::EnterCopyMode),
            "s" => return Some(LocalAction::StartFlash),
            "S" => return Some(LocalAction::SwapPick),
            "=" | "E" => return Some(LocalAction::Equalize),
            "/" => return Some(LocalAction::StartSearch),
            "u" => return Some(LocalAction::StartHints),
            "b" => return Some(LocalAction::ToggleSidebar),
            "B" => return Some(LocalAction::FocusSidebar),
            "a" => return Some(LocalAction::NextAttention),
            "w" => return Some(LocalAction::SessionSwitcher),
            ":" => return Some(LocalAction::CommandPalette),
            "&" => return Some(LocalAction::CloseTab),
            "f" | "P" => return Some(LocalAction::TogglePopup),
            "?" | "o" => return Some(LocalAction::ToggleOverlay),
            "F" => return Some(LocalAction::AgentCli(AgentCliKind::Fork)),
            "W" => return Some(LocalAction::AgentCli(AgentCliKind::ForkWorktree)),
            "V" => return Some(LocalAction::AgentCli(AgentCliKind::Review)),
            "X" => return Some(LocalAction::AgentCli(AgentCliKind::Handoff)),
            "M" => return Some(LocalAction::AgentCli(AgentCliKind::FinishWorktree)),
            "h" => return Some(LocalAction::FocusDir(Direction::Left)),
            "j" => return Some(LocalAction::FocusDir(Direction::Down)),
            "k" => return Some(LocalAction::FocusDir(Direction::Up)),
            "l" => return Some(LocalAction::FocusDir(Direction::Right)),
            "H" => return Some(LocalAction::ResizeDir(Direction::Left)),
            "J" => return Some(LocalAction::ResizeDir(Direction::Down)),
            "K" => return Some(LocalAction::ResizeDir(Direction::Up)),
            "L" => return Some(LocalAction::ResizeDir(Direction::Right)),
            "1" => {
                return Some(LocalAction::SelectTab {
                    index: 1,
                    create_if_missing: false,
                });
            }
            "2" => {
                return Some(LocalAction::SelectTab {
                    index: 2,
                    create_if_missing: false,
                });
            }
            "3" => {
                return Some(LocalAction::SelectTab {
                    index: 3,
                    create_if_missing: false,
                });
            }
            "4" => {
                return Some(LocalAction::SelectTab {
                    index: 4,
                    create_if_missing: false,
                });
            }
            "5" => {
                return Some(LocalAction::SelectTab {
                    index: 5,
                    create_if_missing: false,
                });
            }
            "6" => {
                return Some(LocalAction::SelectTab {
                    index: 6,
                    create_if_missing: false,
                });
            }
            "7" => {
                return Some(LocalAction::SelectTab {
                    index: 7,
                    create_if_missing: false,
                });
            }
            "8" => {
                return Some(LocalAction::SelectTab {
                    index: 8,
                    create_if_missing: false,
                });
            }
            "9" => {
                return Some(LocalAction::SelectTab {
                    index: 9,
                    create_if_missing: false,
                });
            }
            "0" => {
                return Some(LocalAction::SelectTab {
                    index: 10,
                    create_if_missing: false,
                });
            }
            _ => {}
        }
    }

    // Physical-key fallback (in case XKB utf8 is empty).
    match (key, mods.shift) {
        (Key::Digit5, true) | (Key::Backslash, _) => {
            Some(LocalAction::Split(SplitAxis::Horizontal))
        }
        (Key::Quote, true) | (Key::Minus, false) => Some(LocalAction::Split(SplitAxis::Vertical)),
        (Key::KeyC, false) => Some(LocalAction::NewTab),
        (Key::KeyN, false) => Some(LocalAction::NextTab),
        (Key::KeyP, false) => Some(LocalAction::PrevTab),
        (Key::KeyP, true) | (Key::KeyF, false) => Some(LocalAction::TogglePopup),
        (Key::KeyX, false) => Some(LocalAction::ClosePane),
        (Key::KeyZ, false) => Some(LocalAction::ToggleZoom),
        (Key::Comma, false) => Some(LocalAction::StartRenameTab),
        (Key::KeyD, false) => Some(LocalAction::Detach),
        (Key::KeyR, false) => Some(LocalAction::ReloadConfig),
        (Key::BracketLeft, false) => Some(LocalAction::EnterCopyMode),
        (Key::KeyS, false) => Some(LocalAction::StartFlash),
        (Key::KeyS, true) => Some(LocalAction::SwapPick),
        (Key::Equal, false) | (Key::KeyE, true) => Some(LocalAction::Equalize),
        (Key::Slash, false) => Some(LocalAction::StartSearch),
        (Key::KeyU, false) => Some(LocalAction::StartHints),
        (Key::KeyB, false) => Some(LocalAction::ToggleSidebar),
        (Key::KeyB, true) => Some(LocalAction::FocusSidebar),
        (Key::KeyA, false) => Some(LocalAction::NextAttention),
        (Key::KeyW, false) => Some(LocalAction::SessionSwitcher),
        (Key::Semicolon, true) => Some(LocalAction::CommandPalette),
        (Key::Digit7, true) => Some(LocalAction::CloseTab),
        (Key::Slash, true) | (Key::KeyO, false) => Some(LocalAction::ToggleOverlay),
        (Key::KeyF, true) => Some(LocalAction::AgentCli(AgentCliKind::Fork)),
        (Key::KeyW, true) => Some(LocalAction::AgentCli(AgentCliKind::ForkWorktree)),
        (Key::KeyV, true) => Some(LocalAction::AgentCli(AgentCliKind::Review)),
        (Key::KeyX, true) => Some(LocalAction::AgentCli(AgentCliKind::Handoff)),
        (Key::KeyM, true) => Some(LocalAction::AgentCli(AgentCliKind::FinishWorktree)),
        (Key::KeyH, false) => Some(LocalAction::FocusDir(Direction::Left)),
        (Key::KeyJ, false) => Some(LocalAction::FocusDir(Direction::Down)),
        (Key::KeyK, false) => Some(LocalAction::FocusDir(Direction::Up)),
        (Key::KeyL, false) => Some(LocalAction::FocusDir(Direction::Right)),
        (Key::KeyH, true) => Some(LocalAction::ResizeDir(Direction::Left)),
        (Key::KeyJ, true) => Some(LocalAction::ResizeDir(Direction::Down)),
        (Key::KeyK, true) => Some(LocalAction::ResizeDir(Direction::Up)),
        (Key::KeyL, true) => Some(LocalAction::ResizeDir(Direction::Right)),
        (Key::Digit1, false) => Some(LocalAction::SelectTab {
            index: 1,
            create_if_missing: false,
        }),
        (Key::Digit2, false) => Some(LocalAction::SelectTab {
            index: 2,
            create_if_missing: false,
        }),
        (Key::Digit3, false) => Some(LocalAction::SelectTab {
            index: 3,
            create_if_missing: false,
        }),
        (Key::Digit4, false) => Some(LocalAction::SelectTab {
            index: 4,
            create_if_missing: false,
        }),
        (Key::Digit5, false) => Some(LocalAction::SelectTab {
            index: 5,
            create_if_missing: false,
        }),
        (Key::Digit6, false) => Some(LocalAction::SelectTab {
            index: 6,
            create_if_missing: false,
        }),
        (Key::Digit7, false) => Some(LocalAction::SelectTab {
            index: 7,
            create_if_missing: false,
        }),
        (Key::Digit8, false) => Some(LocalAction::SelectTab {
            index: 8,
            create_if_missing: false,
        }),
        (Key::Digit9, false) => Some(LocalAction::SelectTab {
            index: 9,
            create_if_missing: false,
        }),
        (Key::Digit0, false) => Some(LocalAction::SelectTab {
            index: 10,
            create_if_missing: false,
        }),
        _ => None,
    }
}

fn check_direct_action(key: Key, mods: &Modifiers) -> Option<LocalAction> {
    // Alt+1..9 / Alt+0 (slot 10): jump to or create sparse tab slot.
    // Alt+Arrows: direct pane focus (tmux `bind -n M-Left/Right/Up/Down`).
    if mods.alt && !mods.ctrl && !mods.shift && !mods.logo {
        match key {
            Key::Digit1 => {
                return Some(LocalAction::SelectTab {
                    index: 1,
                    create_if_missing: true,
                });
            }
            Key::Digit2 => {
                return Some(LocalAction::SelectTab {
                    index: 2,
                    create_if_missing: true,
                });
            }
            Key::Digit3 => {
                return Some(LocalAction::SelectTab {
                    index: 3,
                    create_if_missing: true,
                });
            }
            Key::Digit4 => {
                return Some(LocalAction::SelectTab {
                    index: 4,
                    create_if_missing: true,
                });
            }
            Key::Digit5 => {
                return Some(LocalAction::SelectTab {
                    index: 5,
                    create_if_missing: true,
                });
            }
            Key::Digit6 => {
                return Some(LocalAction::SelectTab {
                    index: 6,
                    create_if_missing: true,
                });
            }
            Key::Digit7 => {
                return Some(LocalAction::SelectTab {
                    index: 7,
                    create_if_missing: true,
                });
            }
            Key::Digit8 => {
                return Some(LocalAction::SelectTab {
                    index: 8,
                    create_if_missing: true,
                });
            }
            Key::Digit9 => {
                return Some(LocalAction::SelectTab {
                    index: 9,
                    create_if_missing: true,
                });
            }
            Key::Digit0 => {
                return Some(LocalAction::SelectTab {
                    index: 10,
                    create_if_missing: true,
                });
            }
            Key::ArrowLeft => return Some(LocalAction::FocusDir(Direction::Left)),
            Key::ArrowRight => return Some(LocalAction::FocusDir(Direction::Right)),
            Key::ArrowUp => return Some(LocalAction::FocusDir(Direction::Up)),
            Key::ArrowDown => return Some(LocalAction::FocusDir(Direction::Down)),
            _ => {}
        }
    }

    // Dynamic font scaling (`Ctrl+=` / `Ctrl++` / `Ctrl+-` / `Ctrl+0` + numpad variants)
    // and direct pane resizing (`Ctrl+Arrows`).
    if mods.ctrl && !mods.alt && !mods.logo {
        match (key, mods.shift) {
            (Key::Equal, _) | (Key::NumpadAdd, false) => return Some(LocalAction::FontIncrease),
            (Key::Minus, false) | (Key::NumpadSubtract, false) => {
                return Some(LocalAction::FontDecrease);
            }
            (Key::Digit0, false) | (Key::Numpad0, false) => return Some(LocalAction::FontReset),
            (Key::ArrowLeft, false) => return Some(LocalAction::ResizeDir(Direction::Left)),
            (Key::ArrowRight, false) => return Some(LocalAction::ResizeDir(Direction::Right)),
            (Key::ArrowUp, false) => return Some(LocalAction::ResizeDir(Direction::Up)),
            (Key::ArrowDown, false) => return Some(LocalAction::ResizeDir(Direction::Down)),
            _ => {}
        }
    }

    // Standard Linux terminal copy/paste, reload, prompt jumping (OSC 133), & diagnostic overlay.
    if mods.ctrl && mods.shift && !mods.alt && !mods.logo {
        match key {
            Key::KeyC => return Some(LocalAction::CopySelection),
            Key::KeyV => return Some(LocalAction::PasteClipboard),
            Key::KeyO => return Some(LocalAction::ToggleOverlay),
            Key::KeyR => return Some(LocalAction::ReloadConfig),
            Key::KeyX => return Some(LocalAction::EnterCopyMode),
            Key::Space => return Some(LocalAction::StartFlash),
            Key::KeyF => return Some(LocalAction::StartSearch),
            Key::KeyH => return Some(LocalAction::StartHints),
            Key::KeyB => return Some(LocalAction::ToggleSidebar),
            Key::KeyA => return Some(LocalAction::NextAttention),
            Key::KeyS => return Some(LocalAction::SessionSwitcher),
            Key::KeyP => return Some(LocalAction::CommandPalette),
            Key::ArrowUp => return Some(LocalAction::JumpPrompt(-1)),
            Key::ArrowDown => return Some(LocalAction::JumpPrompt(1)),
            _ => {}
        }
    }

    if mods.shift && !mods.ctrl && !mods.alt && !mods.logo {
        match key {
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

/// Build a structured `WireKeyEvent` sent over IPC so `iskra-server` runs
/// `libghostty-vt`'s `KeyEncoder` directly against the focused pane's live Kitty flags.
pub fn to_wire_key_event(
    event: &KeyEvent,
    mods: &Modifiers,
    action: WireKeyAction,
) -> WireKeyEvent {
    let key = evdev_to_ghostty_key(event.raw_code);
    let ghostty_mods = translate_mods(mods);

    let utf8 = if mods.ctrl {
        None
    } else {
        event
            .utf8
            .as_deref()
            .filter(|s| is_valid_ghostty_utf8(s))
            .map(ToOwned::to_owned)
    };

    let mut consumed_mods = Mods::default();
    if utf8.is_some() && mods.shift && !mods.ctrl && !mods.alt {
        consumed_mods = consumed_mods.union(Mods::SHIFT);
    }

    let unshifted_codepoint = keysym_to_unshifted_codepoint(event.keysym, key);

    WireKeyEvent {
        action,
        key: key as i32,
        mods: ghostty_mods.0,
        consumed_mods: consumed_mods.0,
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

    fn mk_event(raw_code: u32, utf8: Option<&str>) -> KeyEvent {
        KeyEvent {
            raw_code,
            keysym: Keysym::NoSymbol,
            utf8: utf8.map(ToOwned::to_owned),
            time: 0,
        }
    }

    fn ctrl() -> Modifiers {
        Modifiers {
            ctrl: true,
            ..Default::default()
        }
    }

    fn shift() -> Modifiers {
        Modifiers {
            shift: true,
            ..Default::default()
        }
    }

    #[test]
    fn ctrl_b_prefix_splits_and_ignores_bare_shift() {
        let mut disp = KeyDispatcher::new();

        // Press Ctrl+b -> enters leader mode
        let r = disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Press);
        assert_eq!(r, KeyDisposition::Consumed { redraw: true });
        assert!(disp.is_leader_active());

        // Release b -> swallowed
        let r = disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Release);
        assert_eq!(r, KeyDisposition::Consumed { redraw: false });
        assert!(disp.is_leader_active());

        // Press ShiftLeft -> stays in leader mode
        let r = disp.process(&mk_event(42, None), &shift(), WireKeyAction::Press);
        assert_eq!(r, KeyDisposition::Consumed { redraw: false });
        assert!(disp.is_leader_active());

        // Press '%' (Digit5 + Shift) -> horizontal split
        let r = disp.process(&mk_event(6, Some("%")), &shift(), WireKeyAction::Press);
        assert_eq!(
            r,
            KeyDisposition::Action(LocalAction::Split(SplitAxis::Horizontal))
        );
        assert!(!disp.is_leader_active());

        // Release '%' -> swallowed
        let r = disp.process(&mk_event(6, Some("%")), &shift(), WireKeyAction::Release);
        assert_eq!(r, KeyDisposition::Consumed { redraw: false });
    }

    #[test]
    fn double_ctrl_b_forwards_literal_prefix() {
        let mut disp = KeyDispatcher::new();
        assert_eq!(
            disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Consumed { redraw: true }
        );
        assert_eq!(
            disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Release),
            KeyDisposition::Consumed { redraw: false }
        );
        assert_eq!(
            disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Forward
        );
        assert!(!disp.is_leader_active());
    }

    #[test]
    fn tmux_window_and_pane_chords_work() {
        struct Case<'a> {
            code: u32,
            utf8: Option<&'a str>,
            mods: Modifiers,
            expected: LocalAction,
        }

        let mut disp = KeyDispatcher::new();
        let cases = [
            Case {
                code: 40,
                utf8: Some("\""),
                mods: shift(),
                expected: LocalAction::Split(SplitAxis::Vertical),
            },
            Case {
                code: 46,
                utf8: Some("c"),
                mods: Modifiers::default(),
                expected: LocalAction::NewTab,
            },
            Case {
                code: 49,
                utf8: Some("n"),
                mods: Modifiers::default(),
                expected: LocalAction::NextTab,
            },
            Case {
                code: 25,
                utf8: Some("p"),
                mods: Modifiers::default(),
                expected: LocalAction::PrevTab,
            },
            Case {
                code: 45,
                utf8: Some("x"),
                mods: Modifiers::default(),
                expected: LocalAction::ClosePane,
            },
            Case {
                code: 44,
                utf8: Some("z"),
                mods: Modifiers::default(),
                expected: LocalAction::ToggleZoom,
            },
            Case {
                code: 51,
                utf8: Some(","),
                mods: Modifiers::default(),
                expected: LocalAction::StartRenameTab,
            },
            Case {
                code: 32,
                utf8: Some("d"),
                mods: Modifiers::default(),
                expected: LocalAction::Detach,
            },
            Case {
                code: 33,
                utf8: Some("f"),
                mods: Modifiers::default(),
                expected: LocalAction::TogglePopup,
            },
            Case {
                code: 105,
                utf8: None,
                mods: Modifiers::default(),
                expected: LocalAction::FocusDir(Direction::Left),
            },
            Case {
                code: 106,
                utf8: None,
                mods: ctrl(),
                expected: LocalAction::ResizeDir(Direction::Right),
            },
            Case {
                code: 35,
                utf8: Some("H"),
                mods: shift(),
                expected: LocalAction::ResizeDir(Direction::Left),
            },
            Case {
                code: 3,
                utf8: Some("2"),
                mods: Modifiers::default(),
                expected: LocalAction::SelectTab {
                    index: 2,
                    create_if_missing: false,
                },
            },
        ];

        for c in &cases {
            assert_eq!(
                disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Press),
                KeyDisposition::Consumed { redraw: true }
            );
            assert_eq!(
                disp.process(&mk_event(c.code, c.utf8), &c.mods, WireKeyAction::Press),
                KeyDisposition::Action(c.expected)
            );
            assert!(!disp.is_leader_active());
        }
    }

    #[test]
    fn alt_numbers_select_or_create_slots_and_ctrl_alt_numbers_forward() {
        let mut disp = KeyDispatcher::new();
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        let ctrl_alt = Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };

        assert_eq!(
            disp.process(&mk_event(6, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::SelectTab {
                index: 5,
                create_if_missing: true,
            })
        );
        assert_eq!(
            disp.process(&mk_event(11, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::SelectTab {
                index: 10,
                create_if_missing: true,
            })
        );
        assert_eq!(
            disp.process(&mk_event(2, None), &ctrl_alt, WireKeyAction::Press),
            KeyDisposition::Forward
        );
    }

    #[test]
    fn alt_arrows_focus_panes_directly() {
        let mut disp = KeyDispatcher::new();
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            disp.process(&mk_event(105, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FocusDir(Direction::Left))
        );
        assert_eq!(
            disp.process(&mk_event(106, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FocusDir(Direction::Right))
        );
        assert_eq!(
            disp.process(&mk_event(103, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FocusDir(Direction::Up))
        );
        assert_eq!(
            disp.process(&mk_event(108, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FocusDir(Direction::Down))
        );
    }

    #[test]
    fn ctrl_arrows_resize_panes_directly_without_breaking_prompt_jump() {
        let mut disp = KeyDispatcher::new();
        assert_eq!(
            disp.process(&mk_event(105, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::ResizeDir(Direction::Left))
        );
        assert_eq!(
            disp.process(&mk_event(106, None), &ctrl(), WireKeyAction::Repeat),
            KeyDisposition::Action(LocalAction::ResizeDir(Direction::Right))
        );
        assert_eq!(
            disp.process(&mk_event(103, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::ResizeDir(Direction::Up))
        );
        assert_eq!(
            disp.process(&mk_event(108, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::ResizeDir(Direction::Down))
        );
        // Matching release is swallowed cleanly.
        assert_eq!(
            disp.process(&mk_event(105, None), &ctrl(), WireKeyAction::Release),
            KeyDisposition::Consumed { redraw: false }
        );
    }

    #[test]
    fn ctrl_shift_arrows_jump_prompts() {
        let mut disp = KeyDispatcher::new();
        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            disp.process(&mk_event(103, None), &ctrl_shift, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::JumpPrompt(-1))
        );
        assert_eq!(
            disp.process(&mk_event(108, None), &ctrl_shift, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::JumpPrompt(1))
        );
    }

    #[test]
    fn font_zoom_and_custom_keybindings_and_unbind_work() {
        let mut disp = KeyDispatcher::new();
        // Built-in Ctrl+= / Ctrl+- / Ctrl+0
        assert_eq!(
            disp.process(&mk_event(13, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FontIncrease)
        );
        assert_eq!(
            disp.process(&mk_event(12, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FontDecrease)
        );
        assert_eq!(
            disp.process(&mk_event(11, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FontReset)
        );

        // Custom leader (`ctrl+a`), unbinding `alt+1`, and custom leader binding `t -> new_tab`.
        let (cfg, warnings) = iskra_config::Config::parse_toml(
            r#"
[keys]
leader = "ctrl+a"

[keys.direct]
"alt+1" = "none"

[keys.leader_bindings]
"t" = "new_tab"
"#,
        )
        .unwrap();
        assert!(warnings.is_empty());
        disp.set_config(cfg.keys);

        // Old Ctrl+b now forwards directly to the PTY.
        assert_eq!(
            disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Forward
        );
        // Alt+1 was explicitly unbound -> forwards to the PTY.
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            disp.process(&mk_event(2, None), &alt, WireKeyAction::Press),
            KeyDisposition::Forward
        );
        // Ctrl+a enters leader mode, then `t` triggers NewTab.
        assert_eq!(
            disp.process(&mk_event(30, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Consumed { redraw: true }
        );
        assert!(disp.is_leader_active());
        assert_eq!(
            disp.process(
                &mk_event(20, Some("t")),
                &Modifiers::default(),
                WireKeyAction::Press
            ),
            KeyDisposition::Action(LocalAction::NewTab)
        );
    }

    #[test]
    fn overlay_dismiss_keys_and_swallow_cleanup() {
        let mut disp = KeyDispatcher::new();
        let none = Modifiers::default();
        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };

        // Bare modifiers never dismiss.
        assert!(!disp.should_dismiss_overlay(&mk_event(42, None), &shift()));
        assert!(!disp.should_dismiss_overlay(&mk_event(29, None), &ctrl()));

        // Standard dismiss keys: Esc, q, ?, Enter, Space, Ctrl+c, Ctrl+g, o, Ctrl+Shift+O.
        assert!(disp.should_dismiss_overlay(&mk_event(1, None), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(16, Some("q")), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(53, Some("?")), &shift()));
        assert!(disp.should_dismiss_overlay(&mk_event(28, None), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(57, Some(" ")), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(46, None), &ctrl()));
        assert!(disp.should_dismiss_overlay(&mk_event(34, None), &ctrl()));
        assert!(disp.should_dismiss_overlay(&mk_event(24, Some("o")), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(24, None), &ctrl_shift));

        // Unrelated keys (including prefix Ctrl+b or 'a') do not dismiss.
        assert!(!disp.should_dismiss_overlay(&mk_event(48, None), &ctrl()));
        assert!(!disp.should_dismiss_overlay(&mk_event(30, Some("a")), &none));

        // Custom direct ToggleOverlay binding also dismisses.
        let (cfg, warnings) = iskra_config::Config::parse_toml(
            r#"
[keys.direct]
"f1" = "toggle_overlay"
"#,
        )
        .unwrap();
        assert!(warnings.is_empty());
        disp.set_config(cfg.keys);
        assert!(disp.should_dismiss_overlay(&mk_event(59, None), &none));

        // Opening overlay via Ctrl+b ? inserts Slash (53) into swallow_releases;
        // clearing it on release prevents swallowing a future unrelated '?' release.
        assert_eq!(
            disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Consumed { redraw: true }
        );
        assert_eq!(
            disp.process(&mk_event(53, Some("?")), &shift(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::ToggleOverlay)
        );
        disp.clear_swallowed_release(53);
        assert_eq!(
            disp.process(&mk_event(53, Some("?")), &shift(), WireKeyAction::Release),
            KeyDisposition::Forward
        );
    }

    #[test]
    fn physical_leader_fallback_covers_agent_cli_bindings() {
        let mut disp = KeyDispatcher::new();
        for (evdev, expected) in [
            (33, AgentCliKind::Fork),           // KeyF + Shift
            (17, AgentCliKind::ForkWorktree),   // KeyW + Shift
            (47, AgentCliKind::Review),         // KeyV + Shift
            (45, AgentCliKind::Handoff),        // KeyX + Shift
            (50, AgentCliKind::FinishWorktree), // KeyM + Shift
        ] {
            assert_eq!(
                disp.process(&mk_event(48, None), &ctrl(), WireKeyAction::Press),
                KeyDisposition::Consumed { redraw: true }
            );
            assert_eq!(
                disp.process(&mk_event(evdev, None), &shift(), WireKeyAction::Press),
                KeyDisposition::Action(LocalAction::AgentCli(expected))
            );
        }
    }
}
