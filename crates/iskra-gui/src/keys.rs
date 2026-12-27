//! Translation from platform-neutral key input to `iskra-proto` `WireKeyEvent`
//! plus tmux-compatible `Ctrl+b` leader keybind dispatch.

use std::collections::HashSet;

use iskra_config::{ConfigAction, DEFAULT_SCROLL_LINES, KeyChord, KeysConfig, LeaderKey, ModSpec};
use iskra_proto::{Direction, SplitAxis, WireJumpStop, WireKeyAction, WireKeyEvent};

use crate::agent_cli::AgentCliKind;
use crate::input::{InputMods, KeyInput};
use iskra_vt::{Key, Mods};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAction {
    ToggleOverlay,
    CopySelection,
    PasteClipboard,
    Detach,
    ScrollUp(isize),
    ScrollDown(isize),
    ScrollTop,
    ScrollBottom,
    JumpTo(WireJumpStop, isize),
    YankLastOutput,
    SelectLastOutput,
    /// List the focused pane's past commands; Enter copies the output of one.
    OutputHistory,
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
    /// Focus the pane focused before this one, in any tab or session.
    LastPane,
    ResizeDir(Direction),
    TogglePopup,
    FontIncrease,
    FontDecrease,
    FontReset,
    ReloadConfig,
    EnterCopyMode,
    /// Enter copy mode and move its cursor one step this way.
    EnterCopyModeMoving(Direction),
    StartFlash,
    StartSearch,
    StartHints,
    ToggleTimeMarks,
    ToggleSidebar,
    CloseSidebar,
    FocusSidebar,
    /// Focus the next agent that needs the user (`waiting` > `error` > `done`).
    NextAttention,
    /// Open the unified Inbox modal (`Ctrl+b i`).
    OpenInbox,
    /// Send the focused pane's last OSC 133 command output to an agent pane.
    SendLastOutputToAgent,
    /// Send, review or clear the notes taken in copy mode (`c`) on a pane's text.
    SendReplyNotes,
    ReviewReplyNotes,
    ClearReplyNotes,
    /// Run an agent interop action (fork / fork into worktree / review / hand off) on the
    /// focused pane through the `iskra` CLI (Slice 8F).
    AgentCli(AgentCliKind),
    SessionSwitcher,
    OpenProject,
    SetSessionCwd,
    /// Ask for a host and show its sessions in this window too (ADR-0029).
    ConnectHost,
    /// Pick a connected host and stop showing it.
    DisconnectHost,
    CommandPalette,
    /// List the toasts shown so far; Enter copies one.
    ToastHistory,
    CloseTab,
    SwapPane(Direction),
    /// Label the panes of the active tab and swap the focused pane with the picked one.
    SwapPick,
    /// Rebalance the active tab's splits to equal sizes.
    Equalize,
    /// Run the `[commands.*]` entry at this index of the loaded config's `commands`.
    RunCommand(usize),
    /// Run the Lua action at this index of the loaded config's `lua_actions` (ADR-0023).
    RunLuaAction(usize),
}

/// What an action does while the sidebar has the keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithSidebarFocus {
    /// Nothing: it is about a pane's content, and no pane has the focus.
    Ignored,
    /// The focus goes back to the pane, then it runs there.
    LeavesSidebar,
    /// The same as from a pane, and the sidebar keeps the focus.
    Unchanged,
    /// Something of its own, about the sidebar itself.
    OnSidebar,
    /// The same as from a pane, for the tab selected in the sidebar. Also when picked from the
    /// command palette opened there.
    OnSelectedTab,
}

impl LocalAction {
    /// Every action is listed, with no catch-all, so that a new one has to choose.
    pub fn with_sidebar_focus(self) -> WithSidebarFocus {
        use WithSidebarFocus::{Ignored, LeavesSidebar, OnSelectedTab, OnSidebar, Unchanged};
        match self {
            Self::CopySelection
            | Self::PasteClipboard
            | Self::ScrollUp(_)
            | Self::ScrollDown(_)
            | Self::ScrollTop
            | Self::ScrollBottom
            | Self::JumpTo(..)
            | Self::YankLastOutput
            | Self::SelectLastOutput
            | Self::EnterCopyMode
            | Self::EnterCopyModeMoving(_)
            | Self::SwapPane(_)
            | Self::SwapPick => Ignored,

            Self::OutputHistory
            | Self::NewTab
            | Self::NextTab
            | Self::PrevTab
            | Self::SelectTab { .. }
            | Self::StartRenameTab
            | Self::Split(_)
            | Self::ToggleZoom
            | Self::LastPane
            | Self::TogglePopup
            | Self::StartFlash
            | Self::StartSearch
            | Self::StartHints
            | Self::NextAttention
            | Self::ToastHistory
            | Self::RunCommand(_)
            | Self::RunLuaAction(_) => LeavesSidebar,

            Self::ToggleOverlay
            | Self::Detach
            | Self::FontIncrease
            | Self::FontDecrease
            | Self::FontReset
            | Self::ReloadConfig
            | Self::ToggleTimeMarks
            | Self::ToggleSidebar
            | Self::CloseSidebar
            | Self::FocusSidebar
            | Self::SessionSwitcher
            | Self::OpenProject
            | Self::SetSessionCwd
            | Self::ConnectHost
            | Self::DisconnectHost
            | Self::CommandPalette
            | Self::OpenInbox
            | Self::Equalize => Unchanged,

            Self::FocusDir(_) | Self::ResizeDir(_) | Self::ClosePane => OnSidebar,

            Self::CloseTab
            | Self::AgentCli(_)
            | Self::SendLastOutputToAgent
            | Self::SendReplyNotes
            | Self::ReviewReplyNotes
            | Self::ClearReplyNotes => OnSelectedTab,
        }
    }
}

pub fn config_action_to_local(act: ConfigAction) -> Option<LocalAction> {
    match act {
        ConfigAction::None => None,
        ConfigAction::ToggleOverlay => Some(LocalAction::ToggleOverlay),
        ConfigAction::CopySelection => Some(LocalAction::CopySelection),
        ConfigAction::PasteClipboard => Some(LocalAction::PasteClipboard),
        ConfigAction::Detach => Some(LocalAction::Detach),
        ConfigAction::ScrollUp(d) => Some(LocalAction::ScrollUp(d)),
        ConfigAction::ScrollDown(d) => Some(LocalAction::ScrollDown(d)),
        ConfigAction::ScrollTop => Some(LocalAction::ScrollTop),
        ConfigAction::ScrollBottom => Some(LocalAction::ScrollBottom),
        ConfigAction::JumpTo(stop, d) => Some(LocalAction::JumpTo(stop, d)),
        ConfigAction::YankLastOutput => Some(LocalAction::YankLastOutput),
        ConfigAction::SelectLastOutput => Some(LocalAction::SelectLastOutput),
        ConfigAction::OutputHistory => Some(LocalAction::OutputHistory),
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
        ConfigAction::LastPane => Some(LocalAction::LastPane),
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
        ConfigAction::ToggleTimeMarks => Some(LocalAction::ToggleTimeMarks),
        ConfigAction::ToggleSidebar => Some(LocalAction::ToggleSidebar),
        ConfigAction::CloseSidebar => Some(LocalAction::CloseSidebar),
        ConfigAction::FocusSidebar => Some(LocalAction::FocusSidebar),
        ConfigAction::NextAttention => Some(LocalAction::NextAttention),
        ConfigAction::OpenInbox => Some(LocalAction::OpenInbox),
        ConfigAction::SendLastOutputToAgent => Some(LocalAction::SendLastOutputToAgent),
        ConfigAction::SendReplyNotes => Some(LocalAction::SendReplyNotes),
        ConfigAction::ReviewReplyNotes => Some(LocalAction::ReviewReplyNotes),
        ConfigAction::ClearReplyNotes => Some(LocalAction::ClearReplyNotes),
        ConfigAction::ForkAgent => Some(LocalAction::AgentCli(AgentCliKind::Fork)),
        ConfigAction::ForkAgentWorktree => Some(LocalAction::AgentCli(AgentCliKind::ForkWorktree)),
        ConfigAction::NewWorktree => Some(LocalAction::AgentCli(AgentCliKind::NewWorktree)),
        ConfigAction::ReviewAgentCross => Some(LocalAction::AgentCli(AgentCliKind::Review)),
        ConfigAction::HandoffAgent => Some(LocalAction::AgentCli(AgentCliKind::Handoff)),
        ConfigAction::FinishWorktree => Some(LocalAction::AgentCli(AgentCliKind::FinishWorktree)),
        ConfigAction::SessionSwitcher => Some(LocalAction::SessionSwitcher),
        ConfigAction::OpenProject => Some(LocalAction::OpenProject),
        ConfigAction::ConnectHost => Some(LocalAction::ConnectHost),
        ConfigAction::DisconnectHost => Some(LocalAction::DisconnectHost),
        ConfigAction::SetSessionCwd => Some(LocalAction::SetSessionCwd),
        ConfigAction::CommandPalette => Some(LocalAction::CommandPalette),
        ConfigAction::ToastHistory => Some(LocalAction::ToastHistory),
        ConfigAction::CloseTab => Some(LocalAction::CloseTab),
        ConfigAction::SwapPane(dir) => Some(LocalAction::SwapPane(dir)),
        ConfigAction::SwapPick => Some(LocalAction::SwapPick),
        ConfigAction::Equalize => Some(LocalAction::Equalize),
        ConfigAction::RunCommand(index) => Some(LocalAction::RunCommand(index)),
        ConfigAction::LuaAction(index) => Some(LocalAction::RunLuaAction(index)),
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
    swallow_releases: HashSet<Key>,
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

    /// Ignore the matching key-release event for `key` (used when exiting modal overlays
    /// so Kitty `REPORT_EVENTS` apps never see a stray key-up for `q`/`Esc`/`y`).
    pub fn swallow_release(&mut self, key: Key) {
        self.swallow_releases.insert(key);
    }

    /// Whether the press of `key`, still held, did something of the window's own. Its repeats are
    /// not for whatever has the keyboard since.
    pub fn is_taken(&self, key: Key) -> bool {
        self.swallow_releases.contains(&key)
    }

    /// Clear any pending swallowed key-release for `key` (used when a modal consumes
    /// the release of the key that opened it).
    pub fn clear_swallowed_release(&mut self, key: Key) {
        self.swallow_releases.remove(&key);
    }

    /// Returns `true` when a key press should dismiss the modal help / diagnostic overlay.
    pub fn should_dismiss_overlay(&self, event: &KeyInput, mods: &InputMods) -> bool {
        let key = event.named_key();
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

    fn is_leader_trigger(&self, key: Key, mods: &InputMods) -> bool {
        self.config
            .leader
            .as_ref()
            .is_some_and(|chord| matches_chord(chord, key, mods))
    }

    /// Classify an incoming keyboard event (`Press`, `Repeat`, or `Release`).
    pub fn process(
        &mut self,
        event: &KeyInput,
        mods: &InputMods,
        action: WireKeyAction,
    ) -> KeyDisposition {
        let key = event.key;
        let named = event.named_key();

        if action == WireKeyAction::Release {
            if self.swallow_releases.remove(&key) {
                return KeyDisposition::Consumed { redraw: false };
            }
            if self.leader_active && is_modifier_key(key) {
                return KeyDisposition::Consumed { redraw: false };
            }
            return KeyDisposition::Forward;
        }
        if action == WireKeyAction::Press {
            // A release that never came, as when the window lost the focus.
            self.swallow_releases.remove(&key);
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
            if self.is_leader_trigger(named, mods) {
                self.leader_active = false;
                return KeyDisposition::Forward;
            }

            self.leader_active = false;
            self.swallow_releases.insert(key);

            // User-configured post-leader overrides take precedence.
            if let Some(cfg_act) = match_custom_leader(
                &self.config.leader_bindings,
                named,
                event.utf8.as_deref(),
                mods,
            ) {
                return match config_action_to_local(cfg_act) {
                    Some(local) => KeyDisposition::Action(local),
                    None => KeyDisposition::Consumed { redraw: true },
                };
            }

            if key == Key::Escape {
                return KeyDisposition::Consumed { redraw: true };
            }

            if let Some(local) = match_leader_action(named, event.utf8.as_deref(), mods) {
                return KeyDisposition::Action(local);
            }

            // Unbound key cancels leader mode cleanly without leaking into the PTY.
            return KeyDisposition::Consumed { redraw: true };
        }

        // Enter leader mode on prefix press.
        if action == WireKeyAction::Press && self.is_leader_trigger(named, mods) {
            self.leader_active = true;
            self.swallow_releases.insert(key);
            return KeyDisposition::Consumed { redraw: true };
        }

        // User-configured direct overrides (including `"none"` to unbind defaults).
        if let Some(cfg_act) = match_custom_direct(&self.config.direct, named, mods) {
            return match config_action_to_local(cfg_act) {
                Some(local) => {
                    self.swallow_releases.insert(key);
                    KeyDisposition::Action(local)
                }
                None => KeyDisposition::Forward,
            };
        }

        // Built-in direct bindings (tab jump `Alt+1..0`, clipboard, font zoom, reload, overlay).
        if let Some(local) = check_direct_action(named, mods) {
            self.swallow_releases.insert(key);
            return KeyDisposition::Action(local);
        }

        // The program was not told of the press, as of an Enter that closed a prompt.
        if action == WireKeyAction::Repeat && self.swallow_releases.contains(&key) {
            return KeyDisposition::Consumed { redraw: false };
        }

        KeyDisposition::Forward
    }
}

fn mods_match(spec: ModSpec, mods: &InputMods) -> bool {
    spec.ctrl == mods.ctrl
        && spec.alt == mods.alt
        && spec.shift == mods.shift
        && spec.logo == mods.logo
}

pub(crate) fn matches_chord(chord: &KeyChord, key: Key, mods: &InputMods) -> bool {
    mods_match(chord.mods, mods) && config_key_name(key) == Some(chord.key)
}

fn match_custom_direct(
    bindings: &[(KeyChord, ConfigAction)],
    key: Key,
    mods: &InputMods,
) -> Option<ConfigAction> {
    bindings
        .iter()
        .rev()
        .find(|(chord, _)| matches_chord(chord, key, mods))
        .map(|(_, act)| *act)
}

fn match_custom_leader(
    bindings: &[(LeaderKey, ConfigAction)],
    key: Key,
    utf8: Option<&str>,
    mods: &InputMods,
) -> Option<ConfigAction> {
    let plain = !mods.ctrl && !mods.alt && !mods.logo;
    let is_text = |ch: char, text: &str| text.chars().eq([ch]);
    let typed = bindings.iter().rev().find(|(bound, _)| match bound {
        LeaderKey::Typed(ch) => plain && utf8.is_some_and(|text| is_text(*ch, text)),
        LeaderKey::Chord(chord) => matches_chord(chord, key, mods),
    });
    // By position: `c` or `1` on a layout that has something else than a letter or digit of its
    // own there (Cyrillic, AZERTY). `C` is only ever Shift+c.
    let types_ascii =
        utf8.is_some_and(|t| t.chars().all(|c| c.is_ascii_alphanumeric())) && utf8 != Some("");
    let by_position = || {
        let name = config_key_name(key).filter(|_| plain && !mods.shift && !types_ascii)?;
        bindings
            .iter()
            .rev()
            .find(|(bound, _)| matches!(bound, LeaderKey::Typed(ch) if is_text(*ch, name)))
    };
    typed.or_else(by_position).map(|(_, act)| *act)
}

/// The key's name in `iskra_config::chords::KEY_NAMES`; `None` for keys no binding can name.
pub fn config_key_name(key: Key) -> Option<&'static str> {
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
        Key::Insert => "insert",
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
        Key::IntlBackslash => "intl_backslash",
        Key::PrintScreen => "print_screen",
        Key::Pause => "pause",
        Key::ContextMenu => "menu",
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
        Key::NumpadMultiply => "numpad_multiply",
        Key::NumpadDivide => "numpad_divide",
        Key::NumpadDecimal | Key::NumpadDelete => "numpad_decimal",
        Key::Numpad0 | Key::NumpadInsert => "numpad_0",
        Key::Numpad1 | Key::NumpadEnd => "numpad_1",
        Key::Numpad2 | Key::NumpadDown => "numpad_2",
        Key::Numpad3 | Key::NumpadPageDown => "numpad_3",
        Key::Numpad4 | Key::NumpadLeft => "numpad_4",
        Key::Numpad5 | Key::NumpadBegin => "numpad_5",
        Key::Numpad6 | Key::NumpadRight => "numpad_6",
        Key::Numpad7 | Key::NumpadHome => "numpad_7",
        Key::Numpad8 | Key::NumpadUp => "numpad_8",
        Key::Numpad9 | Key::NumpadPageUp => "numpad_9",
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

fn match_leader_action(key: Key, utf8: Option<&str>, mods: &InputMods) -> Option<LocalAction> {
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

    // Arrows after `Ctrl+b` start copy mode already moving that way.
    match key {
        Key::ArrowLeft => return Some(LocalAction::EnterCopyModeMoving(Direction::Left)),
        Key::ArrowRight => return Some(LocalAction::EnterCopyModeMoving(Direction::Right)),
        Key::ArrowUp => return Some(LocalAction::EnterCopyModeMoving(Direction::Up)),
        Key::ArrowDown => return Some(LocalAction::EnterCopyModeMoving(Direction::Down)),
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
            ";" => return Some(LocalAction::LastPane),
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
            "t" => return Some(LocalAction::ToggleTimeMarks),
            "b" => return Some(LocalAction::ToggleSidebar),
            "B" => return Some(LocalAction::FocusSidebar),
            "a" => return Some(LocalAction::NextAttention),
            "i" => return Some(LocalAction::OpenInbox),
            "w" => return Some(LocalAction::SessionSwitcher),
            ":" => return Some(LocalAction::CommandPalette),
            "&" => return Some(LocalAction::CloseTab),
            "f" | "P" => return Some(LocalAction::TogglePopup),
            "?" | "o" => return Some(LocalAction::ToggleOverlay),
            "O" => return Some(LocalAction::OpenProject),
            "F" => return Some(LocalAction::AgentCli(AgentCliKind::Fork)),
            "W" => return Some(LocalAction::AgentCli(AgentCliKind::ForkWorktree)),
            "A" => return Some(LocalAction::AgentCli(AgentCliKind::NewWorktree)),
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
        (Key::KeyT, false) => Some(LocalAction::ToggleTimeMarks),
        (Key::KeyB, false) => Some(LocalAction::ToggleSidebar),
        (Key::KeyB, true) => Some(LocalAction::FocusSidebar),
        (Key::KeyA, false) => Some(LocalAction::NextAttention),
        (Key::KeyI, false) => Some(LocalAction::OpenInbox),
        (Key::KeyW, false) => Some(LocalAction::SessionSwitcher),
        (Key::Semicolon, false) => Some(LocalAction::LastPane),
        (Key::Semicolon, true) => Some(LocalAction::CommandPalette),
        (Key::Digit7, true) => Some(LocalAction::CloseTab),
        (Key::Slash, true) | (Key::KeyO, false) => Some(LocalAction::ToggleOverlay),
        (Key::KeyO, true) => Some(LocalAction::OpenProject),
        (Key::KeyF, true) => Some(LocalAction::AgentCli(AgentCliKind::Fork)),
        (Key::KeyW, true) => Some(LocalAction::AgentCli(AgentCliKind::ForkWorktree)),
        (Key::KeyA, true) => Some(LocalAction::AgentCli(AgentCliKind::NewWorktree)),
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

fn check_direct_action(key: Key, mods: &InputMods) -> Option<LocalAction> {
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
            Key::ArrowUp => return Some(LocalAction::JumpTo(WireJumpStop::Prompt, -1)),
            Key::ArrowDown => return Some(LocalAction::JumpTo(WireJumpStop::Prompt, 1)),
            _ => {}
        }
    }

    if mods.shift && !mods.ctrl && !mods.alt && !mods.logo {
        match key {
            Key::PageUp => return Some(LocalAction::ScrollUp(-DEFAULT_SCROLL_LINES)),
            Key::PageDown => return Some(LocalAction::ScrollDown(DEFAULT_SCROLL_LINES)),
            Key::Home => return Some(LocalAction::ScrollTop),
            Key::End => return Some(LocalAction::ScrollBottom),
            _ => {}
        }
    }
    None
}

pub fn translate_mods(m: &InputMods) -> Mods {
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
    event: &KeyInput,
    mods: &InputMods,
    action: WireKeyAction,
) -> WireKeyEvent {
    let key = event.key;
    let ghostty_mods = translate_mods(mods);

    let utf8 = if mods.ctrl {
        // Which control character the key means depends on the layout, so say what it types.
        event.ctrl_char.map(String::from)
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

    WireKeyEvent {
        action,
        key: key as i32,
        mods: ghostty_mods.0,
        consumed_mods: consumed_mods.0,
        composing: event.composing,
        utf8,
        unshifted_codepoint: event.unshifted_codepoint,
    }
}

fn is_valid_ghostty_utf8(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| !matches!(c as u32, 0x00..=0x1F | 0x7F))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_event(key: Key, utf8: Option<&str>) -> KeyInput {
        KeyInput::new(key, None, utf8.map(ToOwned::to_owned))
    }

    fn ctrl() -> InputMods {
        InputMods {
            ctrl: true,
            ..Default::default()
        }
    }

    fn shift() -> InputMods {
        InputMods {
            shift: true,
            ..Default::default()
        }
    }

    #[test]
    fn shortcuts_follow_the_labels_of_the_layout() {
        let labelled = |key, label| KeyInput::new(key, Some(label), None);
        let press = WireKeyAction::Press;
        let copy = KeyDisposition::Action(LocalAction::CopySelection);
        let ctrl_shift = InputMods {
            shift: true,
            ..ctrl()
        };
        let mut disp = KeyDispatcher::new();
        // Dvorak: C is where a US keyboard has I, and J is where it has C.
        let c = disp.process(&labelled(Key::KeyI, 'c'), &ctrl_shift, press);
        assert_eq!(c, copy);
        let j = disp.process(&labelled(Key::KeyC, 'j'), &ctrl_shift, press);
        assert_eq!(j, KeyDisposition::Forward);
        // The release belongs to the key that was pressed.
        let released = disp.process(&labelled(Key::KeyI, 'c'), &ctrl(), WireKeyAction::Release);
        assert_eq!(released, KeyDisposition::Consumed { redraw: false });
        // Alt+1 on AZERTY, where the key types `&`.
        let alt = InputMods {
            alt: true,
            ..Default::default()
        };
        let one = disp.process(&labelled(Key::Digit1, '&'), &alt, press);
        assert!(matches!(
            one,
            KeyDisposition::Action(LocalAction::SelectTab { index: 1, .. })
        ));
    }

    #[test]
    fn ctrl_b_prefix_splits_and_ignores_bare_shift() {
        let mut disp = KeyDispatcher::new();

        // Press Ctrl+b -> enters leader mode
        let r = disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Press);
        assert_eq!(r, KeyDisposition::Consumed { redraw: true });
        assert!(disp.is_leader_active());

        // Release b -> swallowed
        let r = disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Release);
        assert_eq!(r, KeyDisposition::Consumed { redraw: false });
        assert!(disp.is_leader_active());

        // Press ShiftLeft -> stays in leader mode
        let r = disp.process(
            &mk_event(Key::ShiftLeft, None),
            &shift(),
            WireKeyAction::Press,
        );
        assert_eq!(r, KeyDisposition::Consumed { redraw: false });
        assert!(disp.is_leader_active());

        // Press '%' (Digit5 + Shift) -> horizontal split
        let r = disp.process(
            &mk_event(Key::Digit5, Some("%")),
            &shift(),
            WireKeyAction::Press,
        );
        assert_eq!(
            r,
            KeyDisposition::Action(LocalAction::Split(SplitAxis::Horizontal))
        );
        assert!(!disp.is_leader_active());

        // Release '%' -> swallowed
        let r = disp.process(
            &mk_event(Key::Digit5, Some("%")),
            &shift(),
            WireKeyAction::Release,
        );
        assert_eq!(r, KeyDisposition::Consumed { redraw: false });
    }

    #[test]
    fn double_ctrl_b_forwards_literal_prefix() {
        let mut disp = KeyDispatcher::new();
        assert_eq!(
            disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Consumed { redraw: true }
        );
        assert_eq!(
            disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Release),
            KeyDisposition::Consumed { redraw: false }
        );
        assert_eq!(
            disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Forward
        );
        assert!(!disp.is_leader_active());
    }

    #[test]
    fn tmux_window_and_pane_chords_work() {
        struct Case<'a> {
            key: Key,
            utf8: Option<&'a str>,
            mods: InputMods,
            expected: LocalAction,
        }

        let mut disp = KeyDispatcher::new();
        let cases = [
            Case {
                key: Key::Quote,
                utf8: Some("\""),
                mods: shift(),
                expected: LocalAction::Split(SplitAxis::Vertical),
            },
            Case {
                key: Key::KeyC,
                utf8: Some("c"),
                mods: InputMods::default(),
                expected: LocalAction::NewTab,
            },
            Case {
                key: Key::KeyN,
                utf8: Some("n"),
                mods: InputMods::default(),
                expected: LocalAction::NextTab,
            },
            Case {
                key: Key::KeyP,
                utf8: Some("p"),
                mods: InputMods::default(),
                expected: LocalAction::PrevTab,
            },
            Case {
                key: Key::KeyX,
                utf8: Some("x"),
                mods: InputMods::default(),
                expected: LocalAction::ClosePane,
            },
            Case {
                key: Key::KeyZ,
                utf8: Some("z"),
                mods: InputMods::default(),
                expected: LocalAction::ToggleZoom,
            },
            Case {
                key: Key::Comma,
                utf8: Some(","),
                mods: InputMods::default(),
                expected: LocalAction::StartRenameTab,
            },
            Case {
                key: Key::KeyD,
                utf8: Some("d"),
                mods: InputMods::default(),
                expected: LocalAction::Detach,
            },
            Case {
                key: Key::KeyF,
                utf8: Some("f"),
                mods: InputMods::default(),
                expected: LocalAction::TogglePopup,
            },
            Case {
                key: Key::KeyH,
                utf8: Some("h"),
                mods: InputMods::default(),
                expected: LocalAction::FocusDir(Direction::Left),
            },
            Case {
                key: Key::ArrowLeft,
                utf8: None,
                mods: InputMods::default(),
                expected: LocalAction::EnterCopyModeMoving(Direction::Left),
            },
            Case {
                key: Key::ArrowRight,
                utf8: None,
                mods: ctrl(),
                expected: LocalAction::ResizeDir(Direction::Right),
            },
            Case {
                key: Key::KeyH,
                utf8: Some("H"),
                mods: shift(),
                expected: LocalAction::ResizeDir(Direction::Left),
            },
            Case {
                key: Key::Digit2,
                utf8: Some("2"),
                mods: InputMods::default(),
                expected: LocalAction::SelectTab {
                    index: 2,
                    create_if_missing: false,
                },
            },
        ];

        for c in &cases {
            assert_eq!(
                disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Press),
                KeyDisposition::Consumed { redraw: true }
            );
            assert_eq!(
                disp.process(&mk_event(c.key, c.utf8), &c.mods, WireKeyAction::Press),
                KeyDisposition::Action(c.expected)
            );
            assert!(!disp.is_leader_active());
        }
    }

    #[test]
    fn alt_numbers_select_or_create_slots_and_ctrl_alt_numbers_forward() {
        let mut disp = KeyDispatcher::new();
        let alt = InputMods {
            alt: true,
            ..Default::default()
        };
        let ctrl_alt = InputMods {
            ctrl: true,
            alt: true,
            ..Default::default()
        };

        assert_eq!(
            disp.process(&mk_event(Key::Digit5, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::SelectTab {
                index: 5,
                create_if_missing: true,
            })
        );
        assert_eq!(
            disp.process(&mk_event(Key::Digit0, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::SelectTab {
                index: 10,
                create_if_missing: true,
            })
        );
        assert_eq!(
            disp.process(
                &mk_event(Key::Digit1, None),
                &ctrl_alt,
                WireKeyAction::Press
            ),
            KeyDisposition::Forward
        );
    }

    #[test]
    fn alt_arrows_focus_panes_directly() {
        let mut disp = KeyDispatcher::new();
        let alt = InputMods {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            disp.process(&mk_event(Key::ArrowLeft, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FocusDir(Direction::Left))
        );
        assert_eq!(
            disp.process(&mk_event(Key::ArrowRight, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FocusDir(Direction::Right))
        );
        assert_eq!(
            disp.process(&mk_event(Key::ArrowUp, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FocusDir(Direction::Up))
        );
        assert_eq!(
            disp.process(&mk_event(Key::ArrowDown, None), &alt, WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FocusDir(Direction::Down))
        );
    }

    #[test]
    fn ctrl_arrows_resize_panes_directly_without_breaking_prompt_jump() {
        let mut disp = KeyDispatcher::new();
        assert_eq!(
            disp.process(
                &mk_event(Key::ArrowLeft, None),
                &ctrl(),
                WireKeyAction::Press
            ),
            KeyDisposition::Action(LocalAction::ResizeDir(Direction::Left))
        );
        assert_eq!(
            disp.process(
                &mk_event(Key::ArrowRight, None),
                &ctrl(),
                WireKeyAction::Repeat
            ),
            KeyDisposition::Action(LocalAction::ResizeDir(Direction::Right))
        );
        assert_eq!(
            disp.process(&mk_event(Key::ArrowUp, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::ResizeDir(Direction::Up))
        );
        assert_eq!(
            disp.process(
                &mk_event(Key::ArrowDown, None),
                &ctrl(),
                WireKeyAction::Press
            ),
            KeyDisposition::Action(LocalAction::ResizeDir(Direction::Down))
        );
        // Matching release is swallowed cleanly.
        assert_eq!(
            disp.process(
                &mk_event(Key::ArrowLeft, None),
                &ctrl(),
                WireKeyAction::Release
            ),
            KeyDisposition::Consumed { redraw: false }
        );
    }

    #[test]
    fn shift_with_the_paging_keys_scrolls_the_pane() {
        let mut disp = KeyDispatcher::new();
        let shift = InputMods {
            shift: true,
            ..Default::default()
        };
        for (key, action) in [
            (Key::PageUp, LocalAction::ScrollUp(-10)),
            (Key::PageDown, LocalAction::ScrollDown(10)),
            (Key::Home, LocalAction::ScrollTop),
            (Key::End, LocalAction::ScrollBottom),
        ] {
            assert_eq!(
                disp.process(&mk_event(key, None), &shift, WireKeyAction::Press),
                KeyDisposition::Action(action)
            );
        }
        // Without Shift they belong to the program in the pane.
        assert_eq!(
            disp.process(
                &mk_event(Key::Home, None),
                &InputMods::default(),
                WireKeyAction::Press
            ),
            KeyDisposition::Forward
        );
    }

    #[test]
    fn ctrl_shift_arrows_jump_prompts() {
        let mut disp = KeyDispatcher::new();
        let ctrl_shift = InputMods {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            disp.process(
                &mk_event(Key::ArrowUp, None),
                &ctrl_shift,
                WireKeyAction::Press
            ),
            KeyDisposition::Action(LocalAction::JumpTo(WireJumpStop::Prompt, -1))
        );
        assert_eq!(
            disp.process(
                &mk_event(Key::ArrowDown, None),
                &ctrl_shift,
                WireKeyAction::Press
            ),
            KeyDisposition::Action(LocalAction::JumpTo(WireJumpStop::Prompt, 1))
        );
    }

    #[test]
    fn font_zoom_and_custom_keybindings_and_unbind_work() {
        let mut disp = KeyDispatcher::new();
        // Built-in Ctrl+= / Ctrl+- / Ctrl+0
        assert_eq!(
            disp.process(&mk_event(Key::Equal, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FontIncrease)
        );
        assert_eq!(
            disp.process(&mk_event(Key::Minus, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Action(LocalAction::FontDecrease)
        );
        assert_eq!(
            disp.process(&mk_event(Key::Digit0, None), &ctrl(), WireKeyAction::Press),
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
            disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Forward
        );
        // Alt+1 was explicitly unbound -> forwards to the PTY.
        let alt = InputMods {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            disp.process(&mk_event(Key::Digit1, None), &alt, WireKeyAction::Press),
            KeyDisposition::Forward
        );
        // Ctrl+a enters leader mode, then `t` triggers NewTab.
        assert_eq!(
            disp.process(&mk_event(Key::KeyA, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Consumed { redraw: true }
        );
        assert!(disp.is_leader_active());
        assert_eq!(
            disp.process(
                &mk_event(Key::KeyT, Some("t")),
                &InputMods::default(),
                WireKeyAction::Press
            ),
            KeyDisposition::Action(LocalAction::NewTab)
        );
    }

    #[test]
    fn overlay_dismiss_keys_and_swallow_cleanup() {
        let mut disp = KeyDispatcher::new();
        let none = InputMods::default();
        let ctrl_shift = InputMods {
            ctrl: true,
            shift: true,
            ..Default::default()
        };

        // Bare modifiers never dismiss.
        assert!(!disp.should_dismiss_overlay(&mk_event(Key::ShiftLeft, None), &shift()));
        assert!(!disp.should_dismiss_overlay(&mk_event(Key::ControlLeft, None), &ctrl()));

        // Standard dismiss keys: Esc, q, ?, Enter, Space, Ctrl+c, Ctrl+g, o, Ctrl+Shift+O.
        assert!(disp.should_dismiss_overlay(&mk_event(Key::Escape, None), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(Key::KeyQ, Some("q")), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(Key::Slash, Some("?")), &shift()));
        assert!(disp.should_dismiss_overlay(&mk_event(Key::Enter, None), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(Key::Space, Some(" ")), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(Key::KeyC, None), &ctrl()));
        assert!(disp.should_dismiss_overlay(&mk_event(Key::KeyG, None), &ctrl()));
        assert!(disp.should_dismiss_overlay(&mk_event(Key::KeyO, Some("o")), &none));
        assert!(disp.should_dismiss_overlay(&mk_event(Key::KeyO, None), &ctrl_shift));

        // Unrelated keys (including prefix Ctrl+b or 'a') do not dismiss.
        assert!(!disp.should_dismiss_overlay(&mk_event(Key::KeyB, None), &ctrl()));
        assert!(!disp.should_dismiss_overlay(&mk_event(Key::KeyA, Some("a")), &none));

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
        assert!(disp.should_dismiss_overlay(&mk_event(Key::F1, None), &none));

        // Opening overlay via Ctrl+b ? inserts Slash (53) into swallow_releases;
        // clearing it on release prevents swallowing a future unrelated '?' release.
        assert_eq!(
            disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Press),
            KeyDisposition::Consumed { redraw: true }
        );
        assert_eq!(
            disp.process(
                &mk_event(Key::Slash, Some("?")),
                &shift(),
                WireKeyAction::Press
            ),
            KeyDisposition::Action(LocalAction::ToggleOverlay)
        );
        disp.clear_swallowed_release(Key::Slash);
        assert_eq!(
            disp.process(
                &mk_event(Key::Slash, Some("?")),
                &shift(),
                WireKeyAction::Release
            ),
            KeyDisposition::Forward
        );
    }

    #[test]
    fn a_letter_after_the_leader_is_the_one_typed() {
        let bind = |spec: &str| {
            let action = ConfigAction::NewTab;
            vec![(LeaderKey::parse(spec).expect("a leader key"), action)]
        };
        let hit = |spec: &str, key, text: Option<&str>, mods: &InputMods| {
            match_custom_leader(&bind(spec), key, text, mods).is_some()
        };
        let none = InputMods::default();
        assert!(hit("c", Key::KeyC, Some("c"), &none));
        assert!(hit("C", Key::KeyC, Some("C"), &shift()));
        assert!(!hit("C", Key::KeyC, Some("c"), &none));
        assert!(!hit("c", Key::KeyC, Some("C"), &shift()));
        // Dvorak has `c` on the I key, and `j` on the C key.
        assert!(hit("c", Key::KeyI, Some("c"), &none));
        assert!(!hit("c", Key::KeyC, Some("j"), &none));
        // By position where the layout has no such character: Russian, French.
        assert!(hit("c", Key::KeyC, Some("с"), &none));
        assert!(hit("1", Key::Digit1, Some("&"), &none));
        // Named keys in any case.
        assert!(hit("Space", Key::Space, Some(" "), &none));
        assert!(hit("ctrl+x", Key::KeyX, None, &ctrl()));
        assert!(hit("pageup", Key::PageUp, None, &none));
        assert!(hit("esc", Key::Escape, None, &none));
    }

    #[test]
    fn physical_leader_fallback_covers_agent_cli_bindings() {
        let mut disp = KeyDispatcher::new();
        for (key, expected) in [
            (Key::KeyF, AgentCliKind::Fork),
            (Key::KeyW, AgentCliKind::ForkWorktree),
            (Key::KeyA, AgentCliKind::NewWorktree),
            (Key::KeyV, AgentCliKind::Review),
            (Key::KeyX, AgentCliKind::Handoff),
            (Key::KeyM, AgentCliKind::FinishWorktree),
        ] {
            assert_eq!(
                disp.process(&mk_event(Key::KeyB, None), &ctrl(), WireKeyAction::Press),
                KeyDisposition::Consumed { redraw: true }
            );
            assert_eq!(
                disp.process(&mk_event(key, None), &shift(), WireKeyAction::Press),
                KeyDisposition::Action(LocalAction::AgentCli(expected))
            );
        }
    }
}
