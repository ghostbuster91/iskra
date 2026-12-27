//! Unified native GPU modal engine for the Command Palette and scriptable UI primitives
//! (`iskra input` / `iskra pick`, modeled on `rex.ui.input` / `rex.ui.pick`).
//!
//! Pure state machine + action catalog with zero I/O or Wayland dependencies.

use std::collections::HashSet;

use iskra_config::theme_file::{ThemeEntry, ThemeSource};
use iskra_config::{Config, ConfigAction, KeysConfig, LeaderKey, ThemePalette, parse_key_chord};
use iskra_fuzzy::Pattern;
use iskra_proto::{
    Direction, PaneId, SplitAxis, TabId, UiPromptId, WireJumpStop, WirePastOutput, WirePickOption,
    WireUiPromptKind,
};
use iskra_vt::Key;

use crate::agent_cli::AgentCliKind;
use crate::history_search::{Asker, HistoryCommand, HistoryKey, HistorySearch, SearchFrom};
use crate::input::InputMods;
use crate::keys::{LocalAction, config_action_to_local};
use crate::projects::{ProjectEntry, ProjectList, create_preview};
use crate::servers::ServerId;

/// Clickable row hitbox inside an open `UiModal` (in physical surface pixels).
#[derive(Debug, Clone, Copy)]
pub struct ModalHitbox {
    /// Index into `PickState::filtered` (visible filtered list).
    pub filtered_pos: usize,
    pub x0: f32,
    pub x1: f32,
    pub y0: f32,
    pub y1: f32,
}

/// Bounds of the modal card itself (clicks outside cancel the modal).
#[derive(Debug, Clone, Copy, Default)]
pub struct ModalBounds {
    pub card_x0: f32,
    pub card_y0: f32,
    pub card_x1: f32,
    pub card_y1: f32,
    pub active: bool,
}

impl ModalBounds {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        self.active
            && px >= self.card_x0
            && px <= self.card_x1
            && py >= self.card_y0
            && py <= self.card_y1
    }
}

/// Action executed when an entry is chosen from the built-in Command Palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    Local(LocalAction),
    SwitchThemePrompt,
    NewSessionPrompt,
    RenameTabPrompt,
    PopupCommandPrompt,
    ApplyLayout(String),
    /// Run the `[commands.<name>]` entry with this name.
    RunCommand(String),
    /// Run the Lua action with this name (ADR-0023).
    RunLuaAction(String),
}

/// What owns an active `UiModal` so `iskra-gui` knows how to handle submission/cancellation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalOrigin {
    CommandPalette(Vec<PaletteAction>),
    SwitchTheme,
    NewSession,
    /// Open an existing project session or create a new project directory (ADR-0025), on the
    /// server the projects were listed for.
    OpenProject {
        server: ServerId,
        projects: Vec<ProjectEntry>,
    },
    RenameTab(TabId),
    PopupCommand,
    /// Pick the agent pane that receives a pending "send to agent" payload.
    SendToAgent,
    /// Write the note for the quote held in `AppCore::pending_note`.
    ReplyNote,
    /// Mark notes on this pane to drop.
    ReviewNotes(PaneId),
    /// Confirm closing this session of this server, and everything in it.
    CloseSession {
        server: ServerId,
        name: String,
    },
    /// Confirm closing this pane or tab of this server (`[terminal] confirm_close`).
    ConfirmClose {
        server: ServerId,
        target: CloseTarget,
    },
    /// Type a host to show the sessions of (ADR-0029).
    ConnectHost,
    /// Pick a connected host to stop showing; values are server ids.
    DisconnectHost,
    /// Pick a past toast to copy; values are the toasts' full text.
    ToastHistory,
    /// Pick a past command output or agent reply of `pane` to copy, from the server's listing `list`.
    OutputHistory {
        pane: PaneId,
        list: u64,
    },
    Remote(UiPromptId),
    /// Asked by a run of a Lua action, which waits for the answer (ADR-0023).
    Lua(iskra_lua::TaskId),
}

/// What a close from the window ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseTarget {
    Pane(PaneId),
    Tab(TabId),
}

/// Result of feeding a keyboard or mouse event into `UiModal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalOutcome {
    None,
    Redraw,
    RequestPaste,
    /// A key of the history search.
    History(HistoryCommand),
    Submitted {
        origin: ModalOrigin,
        values: Vec<String>,
        indices: Vec<usize>,
    },
    Cancelled {
        origin: ModalOrigin,
        reason: &'static str,
    },
}

/// Single-line UTF-8 text editor with char-indexed cursor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextField {
    pub value: String,
    /// Cursor position in Unicode scalar values (`0..=self.char_len()`).
    pub cursor: usize,
}

impl TextField {
    pub fn new(initial: impl Into<String>) -> Self {
        let value = initial.into();
        let cursor = value.chars().count();
        Self { value, cursor }
    }

    pub fn char_len(&self) -> usize {
        self.value.chars().count()
    }

    fn byte_index_for_char(&self, char_idx: usize) -> usize {
        self.value
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.value.len())
    }

    pub fn insert_str(&mut self, text: &str, max_chars: usize) -> bool {
        let room = max_chars.saturating_sub(self.char_len());
        let printable = text.chars().filter(|ch| !ch.is_control());
        let text: String = printable.take(room).collect();
        let at = self.byte_index_for_char(self.cursor);
        self.value.insert_str(at, &text);
        self.cursor += text.chars().count();
        !text.is_empty()
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let end = self.byte_index_for_char(self.cursor);
        let start = self.byte_index_for_char(self.cursor - 1);
        self.value.drain(start..end);
        self.cursor -= 1;
        true
    }

    pub fn delete(&mut self) -> bool {
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let start = self.byte_index_for_char(self.cursor);
        let end = self.byte_index_for_char(self.cursor + 1);
        self.value.drain(start..end);
        true
    }

    pub fn move_left(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor -= 1;
            true
        } else {
            false
        }
    }

    pub fn move_right(&mut self) -> bool {
        if self.cursor < self.char_len() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    pub fn home(&mut self) -> bool {
        if self.cursor != 0 {
            self.cursor = 0;
            true
        } else {
            false
        }
    }

    pub fn end(&mut self) -> bool {
        let len = self.char_len();
        if self.cursor != len {
            self.cursor = len;
            true
        } else {
            false
        }
    }

    /// Drop the whole text, wherever the cursor is.
    pub fn clear(&mut self) -> bool {
        if self.value.is_empty() {
            return false;
        }
        self.value.clear();
        self.cursor = 0;
        true
    }

    pub fn kill_to_end(&mut self) -> bool {
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let start = self.byte_index_for_char(self.cursor);
        self.value.drain(start..);
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.value.chars().collect();
        let mut idx = self.cursor;
        while idx > 0 && chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        while idx > 0 && !chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        let start = self.byte_index_for_char(idx);
        let end = self.byte_index_for_char(self.cursor);
        self.value.drain(start..end);
        self.cursor = idx;
        true
    }

    pub fn display_value(&self, password: bool) -> String {
        if password {
            "•".repeat(self.char_len())
        } else {
            self.value.clone()
        }
    }
}

/// The longest answer to a text prompt: enough for any token or key on one line.
const MAX_ANSWER_CHARS: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct InputModalState {
    pub title: String,
    pub placeholder: Option<String>,
    pub field: TextField,
    pub confirm_label: Option<String>,
    pub password: bool,
    /// A blank answer is refused instead of submitted.
    pub required: bool,
    /// A blank answer was just refused; the footer says so until the text changes.
    pub refused: bool,
}

impl InputModalState {
    /// The keys worth naming under the field: clearing it once it has text, pasting while empty.
    pub fn footer(&self) -> String {
        if self.refused {
            return "Cannot be empty · Ctrl+V paste · Esc cancel".to_string();
        }
        let confirm = self
            .confirm_label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("confirm");
        let edit = if self.field.value.is_empty() {
            "Ctrl+V paste"
        } else {
            "Ctrl+U clear"
        };
        format!("Enter {confirm} · {edit} · Esc cancel")
    }
}

#[derive(Debug, Clone)]
pub struct PickModalState {
    pub title: String,
    pub placeholder: Option<String>,
    pub field: TextField,
    pub options: Vec<WirePickOption>,
    pub allow_custom: bool,
    pub multi: bool,
    /// Shown in place of rows when nothing is listed (default "No matching items").
    pub empty_message: Option<String>,
    /// Fixed number of base options (`options[base_option_count..]` holds the row for the typed
    /// text: to create a project, or to submit it as it is with `allow_custom`).
    base_option_count: usize,
    /// When `Some(default_dir_display)`, typing a non-matching project name or path appends a
    /// live `+ Create <name>` row at `options[base_option_count]`.
    create_project_base: Option<Option<String>>,
    /// `(option_index, score)` sorted by best match score (or original order when query is empty).
    pub filtered: Vec<(usize, i32)>,
    pub selected_pos: usize,
    /// Checked option indices when `multi == true`.
    pub checked: HashSet<usize>,
}

impl PickModalState {
    pub fn new(
        title: String,
        placeholder: Option<String>,
        initial_query: String,
        options: Vec<WirePickOption>,
        allow_custom: bool,
        multi: bool,
    ) -> Self {
        let base_option_count = options.len();
        let mut st = Self {
            title,
            placeholder,
            field: TextField::new(initial_query),
            options,
            allow_custom,
            multi,
            empty_message: None,
            base_option_count,
            create_project_base: None,
            filtered: Vec::new(),
            selected_pos: 0,
            checked: HashSet::new(),
        };
        st.recompute_filter();
        st
    }

    pub fn recompute_filter(&mut self) {
        self.options.truncate(self.base_option_count);
        let query = self.field.value.trim();
        self.filtered.clear();
        if query.is_empty() {
            for idx in 0..self.base_option_count {
                self.filtered.push((idx, 0));
            }
        } else {
            let pattern = Pattern::new(query);
            for (idx, opt) in self.options[..self.base_option_count].iter().enumerate() {
                if let Some(score) = pattern.score(&opt.label, opt.detail.as_deref()) {
                    self.filtered.push((idx, score));
                }
            }
            self.filtered
                .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            if let Some(ref default_display) = self.create_project_base {
                let exact = self.options[..self.base_option_count]
                    .iter()
                    .any(|o| o.label.eq_ignore_ascii_case(query) || o.value == query);
                if !exact
                    && let Some((label, detail)) = create_preview(query, default_display.as_deref())
                {
                    let create_idx = self.base_option_count;
                    self.options.push(WirePickOption {
                        value: query.to_string(),
                        label,
                        detail: Some(detail),
                    });
                    self.filtered.push((create_idx, i32::MIN));
                }
            } else if self.allow_custom
                && !self.options[..self.base_option_count]
                    .iter()
                    .any(|o| o.label == query || o.value == query)
            {
                // Last, but always there: most new values match some option too.
                self.options.push(WirePickOption {
                    value: query.to_string(),
                    label: format!("+ Use `{query}`"),
                    detail: None,
                });
                self.filtered.push((self.base_option_count, i32::MIN));
            }
        }
        if self.filtered.is_empty() || self.selected_pos >= self.filtered.len() {
            self.selected_pos = 0;
        }
    }

    pub fn move_selection(&mut self, delta: isize) -> bool {
        let len = self.filtered.len();
        if len == 0 {
            return false;
        }
        let next = (self.selected_pos as isize + delta).rem_euclid(len as isize) as usize;
        if next != self.selected_pos {
            self.selected_pos = next;
            true
        } else {
            false
        }
    }

    pub fn toggle_checked_selected(&mut self) -> bool {
        if !self.multi {
            return false;
        }
        let Some(&(opt_idx, _)) = self
            .filtered
            .get(self.selected_pos)
            // The row for the typed text is another one after the next key.
            .filter(|&&(opt_idx, _)| opt_idx < self.base_option_count)
        else {
            return false;
        };
        if !self.checked.remove(&opt_idx) {
            self.checked.insert(opt_idx);
        }
        if !self.filtered.is_empty() {
            self.selected_pos = (self.selected_pos + 1) % self.filtered.len();
        }
        true
    }
}

#[derive(Debug, Clone)]
pub enum ModalKind {
    Input(InputModalState),
    Pick(PickModalState),
    History(Box<HistorySearch>),
}

/// Active native GPU modal overlay (Command Palette, local sub-prompt, or remote `iskra input`/`pick`).
#[derive(Debug, Clone)]
pub struct UiModal {
    pub origin: ModalOrigin,
    pub kind: ModalKind,
}

impl UiModal {
    pub fn remote_id(&self) -> Option<UiPromptId> {
        match self.origin {
            ModalOrigin::Remote(id) => Some(id),
            _ => None,
        }
    }

    pub fn from_wire(id: UiPromptId, prompt: WireUiPromptKind, from: &SearchFrom) -> Self {
        Self::prompt(ModalOrigin::Remote(id), prompt, from)
    }

    /// A prompt answered to `origin`. `from` is for a search of the history.
    pub fn prompt(origin: ModalOrigin, prompt: WireUiPromptKind, from: &SearchFrom) -> Self {
        let kind = match prompt {
            WireUiPromptKind::Input {
                title,
                placeholder,
                initial_value,
                confirm_label,
                password,
                required,
            } => ModalKind::Input(InputModalState {
                title,
                placeholder,
                field: TextField::new(initial_value),
                confirm_label,
                password,
                required,
                refused: false,
            }),
            WireUiPromptKind::Pick {
                title,
                placeholder,
                initial_query,
                options,
                allow_custom,
                multi,
            } => ModalKind::Pick(PickModalState::new(
                title,
                placeholder,
                initial_query,
                options,
                allow_custom,
                multi,
            )),
            WireUiPromptKind::History {
                pane,
                session,
                dir,
                project,
                words,
            } => {
                let asker = Asker {
                    pane,
                    session,
                    dir,
                    project,
                };
                ModalKind::History(Box::new(HistorySearch::new(asker, &words, from)))
            }
        };
        Self { origin, kind }
    }

    /// The command palette: the built-in actions, then the config's layouts, `[commands.*]`
    /// and Lua actions.
    pub fn command_palette(leader: &str, config: &Config) -> Self {
        let (options, actions) = build_command_palette_entries(leader, config);
        Self {
            origin: ModalOrigin::CommandPalette(actions),
            kind: ModalKind::Pick(PickModalState::new(
                "Command Palette".to_string(),
                Some("Type a command…".to_string()),
                String::new(),
                options,
                false,
                false,
            )),
        }
    }

    /// Picker over every theme in `catalog` (built-ins, user themes, Ghostty themes).
    /// Only built-ins show light/dark: external themes are not read until one is picked.
    pub fn theme_picker(current_theme: &str, catalog: &[ThemeEntry]) -> Self {
        let options: Vec<WirePickOption> = catalog
            .iter()
            .map(|entry| {
                let kind = match entry.source {
                    ThemeSource::Builtin => ThemePalette::by_name(&entry.name)
                        .map(|p| if p.is_light() { "light" } else { "dark" })
                        .unwrap_or("built-in"),
                    other => other.label(),
                };
                let detail = if entry.name.eq_ignore_ascii_case(current_theme) {
                    format!("{kind} · active")
                } else {
                    kind.to_string()
                };
                WirePickOption {
                    value: entry.name.clone(),
                    label: entry.name.clone(),
                    detail: Some(detail),
                }
            })
            .collect();
        let mut pick = PickModalState::new(
            "Switch Theme".to_string(),
            Some("Filter themes…".to_string()),
            String::new(),
            options,
            false,
            false,
        );
        if let Some(pos) = pick
            .options
            .iter()
            .position(|o| o.value.eq_ignore_ascii_case(current_theme))
        {
            pick.selected_pos = pos;
        }
        Self {
            origin: ModalOrigin::SwitchTheme,
            kind: ModalKind::Pick(pick),
        }
    }

    /// Picker over agent panes for "send to agent"; values are pane ids.
    pub fn agent_target_picker(candidates: &[crate::agent_send::AgentCandidate]) -> Self {
        let options = candidates
            .iter()
            .map(|c| WirePickOption {
                value: c.pane.0.to_string(),
                label: format!("{} — {}", c.location, c.app),
                detail: Some(format!("pane {} · {}", c.pane.0, c.state)),
            })
            .collect();
        Self {
            origin: ModalOrigin::SendToAgent,
            kind: ModalKind::Pick(PickModalState::new(
                "Send to Agent".to_string(),
                Some("Filter agents…".to_string()),
                String::new(),
                options,
                false,
                false,
            )),
        }
    }

    /// Prompt for a note on `quote` (copy mode `c`). Shorthands expand to verdicts.
    pub fn reply_note_input(quote: &str) -> Self {
        Self {
            origin: ModalOrigin::ReplyNote,
            kind: ModalKind::Input(InputModalState {
                title: format!("Note on “{}”", crate::notes::preview(quote, 48)),
                placeholder: Some(crate::notes::VERDICT_HINT.to_string()),
                field: TextField::default(),
                confirm_label: Some("Add note".to_string()),
                password: false,
                required: false,
                refused: false,
            }),
        }
    }

    /// Multi-select over `pane`'s notes; the submitted ones are dropped. Values are note ids.
    pub fn review_notes_picker(pane: PaneId, notes: &[iskra_proto::WireNote]) -> Self {
        let options = notes
            .iter()
            .enumerate()
            .map(|(i, n)| WirePickOption {
                value: n.id.to_string(),
                label: format!("{}. {}", i + 1, crate::notes::preview(&n.quote, 60)),
                detail: Some(crate::notes::preview(&n.note, 60)),
            })
            .collect();
        Self {
            origin: ModalOrigin::ReviewNotes(pane),
            kind: ModalKind::Pick(PickModalState::new(
                "Drop Notes (Tab marks, Enter drops, Esc keeps all)".to_string(),
                Some("Filter notes…".to_string()),
                String::new(),
                options,
                false,
                true,
            )),
        }
    }

    /// Ask before closing session `name` of `server`, shown as `label`; the submitted value is
    /// `close` to go ahead.
    pub fn close_session_confirm(server: ServerId, name: &str, label: &str, tabs: usize) -> Self {
        let what = match tabs {
            1 => "its tab".to_string(),
            n => format!("its {n} tabs"),
        };
        let option = |value: &str, label: &str| WirePickOption {
            value: value.to_string(),
            label: label.to_string(),
            detail: None,
        };
        Self {
            origin: ModalOrigin::CloseSession {
                server,
                name: name.to_string(),
            },
            kind: ModalKind::Pick(PickModalState::new(
                format!("Close session “{label}” and {what}?"),
                None,
                String::new(),
                vec![option("close", "Close session"), option("keep", "Keep it")],
                false,
                false,
            )),
        }
    }

    /// Ask before closing `target`; the submitted value is `close` to go ahead. `tab` is the
    /// label of the tab to close, and `running` the programs that would end with it, when known.
    pub fn close_confirm(
        server: ServerId,
        target: CloseTarget,
        tab: Option<&str>,
        running: &[String],
    ) -> Self {
        let (what, close) = match (target, tab) {
            (CloseTarget::Pane(_), _) => ("pane".to_string(), "Close pane"),
            (CloseTarget::Tab(_), Some(label)) => (format!("tab “{label}”"), "Close tab"),
            (CloseTarget::Tab(_), None) => ("tab".to_string(), "Close tab"),
        };
        let mut names: Vec<&str> = Vec::new();
        for name in running {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        let title = match names.as_slice() {
            [] => format!("Close {what}?"),
            [one] => format!("Close {what}? {one} is running"),
            [one, two] => format!("Close {what}? {one} and {two} are running"),
            [one, two, rest @ ..] => format!(
                "Close {what}? {one}, {two} and {} more are running",
                rest.len()
            ),
        };
        let option = |value: &str, label: &str| WirePickOption {
            value: value.to_string(),
            label: label.to_string(),
            detail: None,
        };
        Self {
            origin: ModalOrigin::ConfirmClose { server, target },
            kind: ModalKind::Pick(PickModalState::new(
                title,
                None,
                String::new(),
                vec![option("keep", "Keep it"), option("close", close)],
                false,
                false,
            )),
        }
    }

    /// Picker over the toasts shown so far, newest first; values are their full text.
    pub fn toast_history_picker(log: &crate::toasts::ToastLog, now: std::time::Instant) -> Self {
        let options = log
            .newest_first()
            .map(|entry| WirePickOption {
                value: entry.text(),
                label: entry.one_line(),
                detail: Some(entry.age_label(now)),
            })
            .collect();
        Self {
            origin: ModalOrigin::ToastHistory,
            kind: ModalKind::Pick(PickModalState::new(
                "Notification History (Enter copies)".to_string(),
                Some("Filter notifications…".to_string()),
                String::new(),
                options,
                false,
                false,
            )),
        }
    }

    /// Picker over `pane`'s past commands and agent replies, newest first as the server listed
    /// them.
    pub fn output_history_picker(pane: PaneId, list: u64, outputs: Vec<WirePastOutput>) -> Self {
        let options = outputs
            .into_iter()
            .map(|output| {
                let count = |n: u32| format!("{n} {}", if n == 1 { "line" } else { "lines" });
                let (label, detail) = match output {
                    WirePastOutput::Command {
                        command,
                        last_line,
                        rows,
                    } => (command, format!("{} · {last_line}", count(rows))),
                    WirePastOutput::AgentReply {
                        app,
                        prompt,
                        first_line,
                        lines,
                    } => {
                        let who = app.as_deref().unwrap_or("agent");
                        let detail = format!("{who} reply · {}", count(lines));
                        match prompt {
                            Some(prompt) => (prompt, format!("{detail} · {first_line}")),
                            None => (first_line, detail),
                        }
                    }
                };
                WirePickOption {
                    value: label.clone(),
                    label,
                    detail: Some(detail),
                }
            })
            .collect();
        Self {
            origin: ModalOrigin::OutputHistory { pane, list },
            kind: ModalKind::Pick(PickModalState::new(
                "Command Output / Agent Reply History (Enter copies)".to_string(),
                Some("Filter commands and prompts…".to_string()),
                String::new(),
                options,
                false,
                false,
            )),
        }
    }

    /// Picker over the projects `list` holds, listed on `server`.
    pub fn open_project_picker(server: ServerId, list: ProjectList) -> Self {
        let options: Vec<WirePickOption> = list
            .projects
            .iter()
            .map(|p| {
                let detail = match &p.session {
                    Some(sess) if sess == &p.name => format!("active · {}", p.display_path),
                    Some(sess) => format!("active ({sess}) · {}", p.display_path),
                    None => p.display_path.clone(),
                };
                WirePickOption {
                    value: p.path.clone(),
                    label: p.name.clone(),
                    detail: Some(detail),
                }
            })
            .collect();
        let placeholder = match &list.default_dir_display {
            Some(base) => format!("Filter projects or type a new name (creates in {base})…"),
            None => "Filter projects or type a path (`~/...` or `/...`)…".to_string(),
        };
        let mut pick = PickModalState::new(
            "Open Project".to_string(),
            Some(placeholder),
            String::new(),
            options,
            false,
            false,
        );
        pick.empty_message = list.hint;
        pick.create_project_base = Some(list.default_dir_display);
        pick.recompute_filter();
        Self {
            origin: ModalOrigin::OpenProject {
                server,
                projects: list.projects,
            },
            kind: ModalKind::Pick(pick),
        }
    }

    /// Ask for a host to show the sessions of, as `ssh` takes it.
    pub fn connect_host_input() -> Self {
        Self {
            origin: ModalOrigin::ConnectHost,
            kind: ModalKind::Input(InputModalState {
                title: "Connect Host".to_string(),
                placeholder: Some("host, or user@host, as ssh takes it".to_string()),
                field: TextField::default(),
                confirm_label: Some("Connect".to_string()),
                password: false,
                required: true,
                refused: false,
            }),
        }
    }

    /// Picker over the hosts the window shows besides its own (`(id, host, state)`); the
    /// submitted value is the picked one's id.
    pub fn disconnect_host_picker(hosts: &[(ServerId, String, String)]) -> Self {
        let options = hosts
            .iter()
            .map(|(id, host, state)| WirePickOption {
                value: id.0.to_string(),
                label: host.clone(),
                detail: Some(state.clone()),
            })
            .collect();
        Self {
            origin: ModalOrigin::DisconnectHost,
            kind: ModalKind::Pick(PickModalState::new(
                "Disconnect Host".to_string(),
                Some("Filter hosts…".to_string()),
                String::new(),
                options,
                false,
                false,
            )),
        }
    }

    pub fn new_session_input() -> Self {
        Self {
            origin: ModalOrigin::NewSession,
            kind: ModalKind::Input(InputModalState {
                title: "New Session".to_string(),
                placeholder: Some("name, or host:name on another host".to_string()),
                field: TextField::default(),
                confirm_label: Some("Create & switch".to_string()),
                password: false,
                required: false,
                refused: false,
            }),
        }
    }

    pub fn rename_tab_input(tab: TabId, current_name: String) -> Self {
        Self {
            origin: ModalOrigin::RenameTab(tab),
            kind: ModalKind::Input(InputModalState {
                title: "Rename Tab".to_string(),
                placeholder: Some("tab name".to_string()),
                field: TextField::new(current_name),
                confirm_label: Some("Rename".to_string()),
                password: false,
                required: false,
                refused: false,
            }),
        }
    }

    pub fn popup_command_input() -> Self {
        Self {
            origin: ModalOrigin::PopupCommand,
            kind: ModalKind::Input(InputModalState {
                title: "Run Command in Floating Popup".to_string(),
                placeholder: Some("lazygit".to_string()),
                field: TextField::default(),
                confirm_label: Some("Run".to_string()),
                password: false,
                required: false,
                refused: false,
            }),
        }
    }

    /// Value of the highlighted row of a single-select picker (`None` for inputs, multi-select
    /// pickers, or when the filter matches nothing).
    pub fn highlighted_value(&self) -> Option<&str> {
        match &self.kind {
            ModalKind::Pick(st) if !st.multi => st
                .filtered
                .get(st.selected_pos)
                .map(|&(idx, _)| st.options[idx].value.as_str()),
            _ => None,
        }
    }

    /// Label of the highlighted row of a single-select picker, as the user reads it.
    pub fn highlighted_label(&self) -> Option<&str> {
        match &self.kind {
            ModalKind::Pick(st) if !st.multi => st
                .filtered
                .get(st.selected_pos)
                .map(|&(idx, _)| st.options[idx].label.as_str()),
            _ => None,
        }
    }

    pub fn paste_text(&mut self, text: &str) -> bool {
        // Take the first line for single-line modal prompts.
        let first_line = text.lines().next().unwrap_or("");
        match &mut self.kind {
            ModalKind::Input(st) => {
                let changed = st.field.insert_str(first_line, MAX_ANSWER_CHARS);
                st.refused &= !changed;
                changed
            }
            ModalKind::Pick(st) => {
                let changed = st.field.insert_str(first_line, 128);
                if changed {
                    st.selected_pos = 0;
                    st.recompute_filter();
                }
                changed
            }
            ModalKind::History(search) => search.insert_text(first_line),
        }
    }

    pub fn history_search(&mut self) -> Option<&mut HistorySearch> {
        match &mut self.kind {
            ModalKind::History(search) => Some(search),
            _ => None,
        }
    }

    /// What `key` of a history search comes to.
    fn history_outcome(&self, key: HistoryKey) -> ModalOutcome {
        match key {
            HistoryKey::None => ModalOutcome::None,
            HistoryKey::Changed => ModalOutcome::Redraw,
            HistoryKey::Command(command) => ModalOutcome::History(command),
            HistoryKey::Take(text) => ModalOutcome::Submitted {
                origin: self.origin.clone(),
                values: vec![text],
                indices: Vec::new(),
            },
        }
    }

    pub fn handle_scroll(&mut self, steps: i32) -> bool {
        if steps == 0 {
            return false;
        }
        match &mut self.kind {
            ModalKind::Input(_) => false,
            ModalKind::Pick(st) => st.move_selection(steps as isize),
            ModalKind::History(search) => search.move_selection(steps as isize),
        }
    }

    pub fn handle_row_click(&mut self, filtered_pos: usize) -> ModalOutcome {
        let st = match &mut self.kind {
            ModalKind::Pick(st) => st,
            ModalKind::Input(_) => return ModalOutcome::None,
            ModalKind::History(search) => {
                let taken = search.take_row(filtered_pos);
                return self.history_outcome(taken);
            }
        };
        let Some(&(opt_idx, _)) = st.filtered.get(filtered_pos) else {
            return ModalOutcome::None;
        };
        st.selected_pos = filtered_pos;
        if st.multi {
            if !st.checked.remove(&opt_idx) {
                st.checked.insert(opt_idx);
            }
            return ModalOutcome::Redraw;
        }
        let val = st.options[opt_idx].value.clone();
        ModalOutcome::Submitted {
            origin: self.origin.clone(),
            values: vec![val],
            indices: vec![opt_idx],
        }
    }

    pub fn handle_key(&mut self, key: Key, utf8: Option<&str>, mods: &InputMods) -> ModalOutcome {
        // Universal cancel shortcuts: Esc, Ctrl+C, Ctrl+G.
        if key == Key::Escape
            || (mods.ctrl && !mods.alt && !mods.logo && matches!(key, Key::KeyC | Key::KeyG))
        {
            return ModalOutcome::Cancelled {
                origin: self.origin.clone(),
                reason: "escape",
            };
        }

        // Clipboard paste into input / filter (`Ctrl+V` or `Ctrl+Shift+V`).
        if mods.ctrl && !mods.alt && !mods.logo && key == Key::KeyV {
            return ModalOutcome::RequestPaste;
        }

        match &mut self.kind {
            ModalKind::History(search) => {
                let done = search.handle_key(key, utf8, mods);
                self.history_outcome(done)
            }
            ModalKind::Input(st) => {
                if matches!(key, Key::Enter | Key::NumpadEnter) {
                    if st.required && st.field.value.trim().is_empty() {
                        st.refused = true;
                        return ModalOutcome::Redraw;
                    }
                    return ModalOutcome::Submitted {
                        origin: self.origin.clone(),
                        values: vec![st.field.value.clone()],
                        indices: Vec::new(),
                    };
                }
                if handle_text_field_key(&mut st.field, key, utf8, mods, MAX_ANSWER_CHARS) {
                    st.refused = false;
                    ModalOutcome::Redraw
                } else {
                    ModalOutcome::None
                }
            }
            ModalKind::Pick(st) => match key {
                Key::ArrowDown => {
                    if st.move_selection(1) {
                        ModalOutcome::Redraw
                    } else {
                        ModalOutcome::None
                    }
                }
                Key::ArrowUp => {
                    if st.move_selection(-1) {
                        ModalOutcome::Redraw
                    } else {
                        ModalOutcome::None
                    }
                }
                Key::PageDown => {
                    if st.move_selection(8) {
                        ModalOutcome::Redraw
                    } else {
                        ModalOutcome::None
                    }
                }
                Key::PageUp => {
                    if st.move_selection(-8) {
                        ModalOutcome::Redraw
                    } else {
                        ModalOutcome::None
                    }
                }
                Key::KeyN | Key::KeyJ if mods.ctrl && !mods.alt && !mods.logo => {
                    if st.move_selection(1) {
                        ModalOutcome::Redraw
                    } else {
                        ModalOutcome::None
                    }
                }
                Key::KeyP | Key::KeyK if mods.ctrl && !mods.alt && !mods.logo => {
                    if st.move_selection(-1) {
                        ModalOutcome::Redraw
                    } else {
                        ModalOutcome::None
                    }
                }
                Key::Tab if st.multi => {
                    if st.toggle_checked_selected() {
                        ModalOutcome::Redraw
                    } else {
                        ModalOutcome::None
                    }
                }
                Key::Enter | Key::NumpadEnter => {
                    if st.multi && !st.checked.is_empty() {
                        let mut indices: Vec<usize> = st.checked.iter().copied().collect();
                        indices.sort_unstable();
                        let values = indices
                            .iter()
                            .map(|&idx| st.options[idx].value.clone())
                            .collect();
                        return ModalOutcome::Submitted {
                            origin: self.origin.clone(),
                            values,
                            indices,
                        };
                    }
                    if let Some(&(opt_idx, _)) = st.filtered.get(st.selected_pos) {
                        let val = st.options[opt_idx].value.clone();
                        return ModalOutcome::Submitted {
                            origin: self.origin.clone(),
                            values: vec![val],
                            // The typed text is not one of the options.
                            indices: if st.allow_custom && opt_idx >= st.base_option_count {
                                Vec::new()
                            } else {
                                vec![opt_idx]
                            },
                        };
                    }
                    ModalOutcome::None
                }
                _ => {
                    let prev_val = st.field.value.clone();
                    let changed = handle_text_field_key(&mut st.field, key, utf8, mods, 128);
                    if changed {
                        if st.field.value != prev_val {
                            st.selected_pos = 0;
                            st.recompute_filter();
                        }
                        ModalOutcome::Redraw
                    } else {
                        ModalOutcome::None
                    }
                }
            },
        }
    }
}

pub(crate) fn handle_text_field_key(
    field: &mut TextField,
    key: Key,
    utf8: Option<&str>,
    mods: &InputMods,
    max_chars: usize,
) -> bool {
    if mods.ctrl && !mods.alt && !mods.logo {
        return match key {
            Key::KeyA => field.home(),
            Key::KeyE => field.end(),
            Key::KeyU => field.clear(),
            Key::KeyK => field.kill_to_end(),
            Key::KeyW => field.delete_word_back(),
            Key::KeyH => field.backspace(),
            Key::KeyD => field.delete(),
            Key::KeyB => field.move_left(),
            Key::KeyF => field.move_right(),
            _ => false,
        };
    }

    match key {
        Key::Backspace => field.backspace(),
        Key::Delete => field.delete(),
        Key::ArrowLeft => field.move_left(),
        Key::ArrowRight => field.move_right(),
        Key::Home => field.home(),
        Key::End => field.end(),
        _ => {
            if !mods.ctrl
                && !mods.alt
                && !mods.logo
                && let Some(s) = utf8
            {
                field.insert_str(s, max_chars)
            } else {
                false
            }
        }
    }
}

fn build_command_palette_entries(
    leader: &str,
    config: &Config,
) -> (Vec<WirePickOption>, Vec<PaletteAction>) {
    let mut options = Vec::new();
    let mut actions = Vec::new();

    let keys = &config.keys;
    // `detail` is the default key, unless the config binds the action to another.
    let mut push = |label: String, detail: Option<String>, act: PaletteAction| {
        let local = match &act {
            PaletteAction::Local(local) => Some(*local),
            PaletteAction::RenameTabPrompt => Some(LocalAction::StartRenameTab),
            _ => None,
        };
        let detail = local
            .and_then(|local| configured_shortcut(leader, keys, local))
            .or(detail);
        options.push(WirePickOption {
            value: label.clone(),
            label,
            detail,
        });
        actions.push(act);
    };

    // The default keys, as long as the config gives them nothing else to do.
    let l = |suffix: char| -> Option<String> {
        let taken = |(key, _): &(LeaderKey, ConfigAction)| *key == LeaderKey::Typed(suffix);
        let free = leader != "disabled" && !keys.leader_bindings.iter().any(taken);
        free.then(|| format!("{leader} {suffix}"))
    };
    let d = |label: &str| -> Option<String> {
        let chord = parse_key_chord(label).ok();
        let taken = keys.direct.iter().any(|(c, _)| Some(c) == chord.as_ref());
        (!taken).then(|| label.to_string())
    };

    // Panes
    push(
        "Pane: Split Horizontal (Left / Right)".to_string(),
        l('%'),
        PaletteAction::Local(LocalAction::Split(SplitAxis::Horizontal)),
    );
    push(
        "Pane: Split Vertical (Top / Bottom)".to_string(),
        l('"'),
        PaletteAction::Local(LocalAction::Split(SplitAxis::Vertical)),
    );
    push(
        "Pane: Toggle Zoom".to_string(),
        l('z'),
        PaletteAction::Local(LocalAction::ToggleZoom),
    );
    push(
        "Pane: Close Active Pane".to_string(),
        l('x'),
        PaletteAction::Local(LocalAction::ClosePane),
    );
    push(
        "Pane: Focus Left".to_string(),
        d("Alt+Left"),
        PaletteAction::Local(LocalAction::FocusDir(Direction::Left)),
    );
    push(
        "Pane: Focus Right".to_string(),
        d("Alt+Right"),
        PaletteAction::Local(LocalAction::FocusDir(Direction::Right)),
    );
    push(
        "Pane: Focus Up".to_string(),
        d("Alt+Up"),
        PaletteAction::Local(LocalAction::FocusDir(Direction::Up)),
    );
    push(
        "Pane: Focus Down".to_string(),
        d("Alt+Down"),
        PaletteAction::Local(LocalAction::FocusDir(Direction::Down)),
    );
    push(
        "Pane: Focus Last Pane".to_string(),
        l(';'),
        PaletteAction::Local(LocalAction::LastPane),
    );
    push(
        "Pane: Swap Left".to_string(),
        None,
        PaletteAction::Local(LocalAction::SwapPane(Direction::Left)),
    );
    push(
        "Pane: Swap Right".to_string(),
        None,
        PaletteAction::Local(LocalAction::SwapPane(Direction::Right)),
    );
    push(
        "Pane: Swap Up".to_string(),
        None,
        PaletteAction::Local(LocalAction::SwapPane(Direction::Up)),
    );
    push(
        "Pane: Swap Down".to_string(),
        None,
        PaletteAction::Local(LocalAction::SwapPane(Direction::Down)),
    );
    push(
        "Pane: Swap With…".to_string(),
        l('S'),
        PaletteAction::Local(LocalAction::SwapPick),
    );
    push(
        "Pane: Equalize Sizes".to_string(),
        l('='),
        PaletteAction::Local(LocalAction::Equalize),
    );
    push(
        "Pane: Toggle Floating Popup".to_string(),
        l('f'),
        PaletteAction::Local(LocalAction::TogglePopup),
    );
    push(
        "Popup: Run Command…".to_string(),
        Some("input".to_string()),
        PaletteAction::PopupCommandPrompt,
    );

    // Tabs & Sessions
    push(
        "Tab: New Tab".to_string(),
        l('c'),
        PaletteAction::Local(LocalAction::NewTab),
    );
    push(
        "Tab: Next Tab".to_string(),
        l('n'),
        PaletteAction::Local(LocalAction::NextTab),
    );
    push(
        "Tab: Previous Tab".to_string(),
        l('p'),
        PaletteAction::Local(LocalAction::PrevTab),
    );
    push(
        "Tab: Rename Tab…".to_string(),
        l(','),
        PaletteAction::RenameTabPrompt,
    );
    push(
        "Tab: Close Tab".to_string(),
        l('&'),
        PaletteAction::Local(LocalAction::CloseTab),
    );
    push(
        "Session: Switch Workspace / Session".to_string(),
        d("Ctrl+Shift+S"),
        PaletteAction::Local(LocalAction::SessionSwitcher),
    );
    push(
        "Session: Open Project…".to_string(),
        l('O'),
        PaletteAction::Local(LocalAction::OpenProject),
    );
    push(
        "Session: Set Root Directory (Current Pane)".to_string(),
        None,
        PaletteAction::Local(LocalAction::SetSessionCwd),
    );
    push(
        "Session: New Session…".to_string(),
        Some("input".to_string()),
        PaletteAction::NewSessionPrompt,
    );
    push(
        "Session: Detach".to_string(),
        l('d'),
        PaletteAction::Local(LocalAction::Detach),
    );
    push(
        "Host: Connect…".to_string(),
        Some("input".to_string()),
        PaletteAction::Local(LocalAction::ConnectHost),
    );
    push(
        "Host: Disconnect…".to_string(),
        None,
        PaletteAction::Local(LocalAction::DisconnectHost),
    );

    push(
        "Pane: Toggle Time Marks".to_string(),
        l('t'),
        PaletteAction::Local(LocalAction::ToggleTimeMarks),
    );

    // Agent Sidebar
    push(
        "Sidebar: Toggle Agent Sidebar".to_string(),
        d("Ctrl+Shift+B"),
        PaletteAction::Local(LocalAction::ToggleSidebar),
    );
    push(
        "Sidebar: Close Agent Sidebar".to_string(),
        None,
        PaletteAction::Local(LocalAction::CloseSidebar),
    );
    push(
        "Sidebar: Focus Agent Sidebar".to_string(),
        l('B'),
        PaletteAction::Local(LocalAction::FocusSidebar),
    );
    push(
        "Agent: Open Inbox".to_string(),
        l('i'),
        PaletteAction::Local(LocalAction::OpenInbox),
    );
    push(
        "Agent: Jump to Next Agent Needing Attention".to_string(),
        d("Ctrl+Shift+A"),
        PaletteAction::Local(LocalAction::NextAttention),
    );
    push(
        "Agent: Send Last Command Output / Agent Reply".to_string(),
        Some("copy mode a".to_string()),
        PaletteAction::Local(LocalAction::SendLastOutputToAgent),
    );
    push(
        "Agent: Send Notes".to_string(),
        Some("copy mode C".to_string()),
        PaletteAction::Local(LocalAction::SendReplyNotes),
    );
    push(
        "Agent: Review Notes".to_string(),
        None,
        PaletteAction::Local(LocalAction::ReviewReplyNotes),
    );
    push(
        "Agent: Clear Notes".to_string(),
        None,
        PaletteAction::Local(LocalAction::ClearReplyNotes),
    );
    push(
        "Agent: Fork Session".to_string(),
        l('F'),
        PaletteAction::Local(LocalAction::AgentCli(AgentCliKind::Fork)),
    );
    push(
        "Agent: Fork into Worktree…".to_string(),
        l('W'),
        PaletteAction::Local(LocalAction::AgentCli(AgentCliKind::ForkWorktree)),
    );
    push(
        "Agent: New Worktree…".to_string(),
        l('A'),
        PaletteAction::Local(LocalAction::AgentCli(AgentCliKind::NewWorktree)),
    );
    push(
        "Agent: Cross-Review Changes".to_string(),
        l('V'),
        PaletteAction::Local(LocalAction::AgentCli(AgentCliKind::Review)),
    );
    push(
        "Agent: Hand Off…".to_string(),
        l('X'),
        PaletteAction::Local(LocalAction::AgentCli(AgentCliKind::Handoff)),
    );
    push(
        "Agent: Merge Worktree (/iskra:merge)".to_string(),
        l('M'),
        PaletteAction::Local(LocalAction::AgentCli(AgentCliKind::FinishWorktree)),
    );

    // Navigation, Copy & Hints
    push(
        "Copy: Enter Vi Copy Mode".to_string(),
        d("Ctrl+Shift+X"),
        PaletteAction::Local(LocalAction::EnterCopyMode),
    );
    push(
        "Jump: Flash Jump Labels".to_string(),
        d("Ctrl+Shift+Space"),
        PaletteAction::Local(LocalAction::StartFlash),
    );
    push(
        "Search: Search Scrollback".to_string(),
        d("Ctrl+Shift+F"),
        PaletteAction::Local(LocalAction::StartSearch),
    );
    push(
        "Hints: Open / Yank Regex Hints".to_string(),
        d("Ctrl+Shift+H"),
        PaletteAction::Local(LocalAction::StartHints),
    );
    push(
        "Scroll: Jump to Top of Scrollback".to_string(),
        d("Shift+Home"),
        PaletteAction::Local(LocalAction::ScrollTop),
    );
    push(
        "Scroll: Jump to Bottom of Scrollback".to_string(),
        d("Shift+End"),
        PaletteAction::Local(LocalAction::ScrollBottom),
    );
    push(
        "Prompt: Jump to Previous Shell Prompt / Agent Turn".to_string(),
        d("Ctrl+Shift+Up"),
        PaletteAction::Local(LocalAction::JumpTo(WireJumpStop::Prompt, -1)),
    );
    push(
        "Prompt: Jump to Next Shell Prompt / Agent Turn".to_string(),
        d("Ctrl+Shift+Down"),
        PaletteAction::Local(LocalAction::JumpTo(WireJumpStop::Prompt, 1)),
    );
    push(
        "Prompt: Jump to Previous Failed Command".to_string(),
        None,
        PaletteAction::Local(LocalAction::JumpTo(WireJumpStop::FailedCommand, -1)),
    );
    push(
        "Prompt: Jump to Next Failed Command".to_string(),
        None,
        PaletteAction::Local(LocalAction::JumpTo(WireJumpStop::FailedCommand, 1)),
    );
    push(
        "Prompt: Yank Last Command Output / Agent Reply".to_string(),
        Some("Copy: Y".to_string()),
        PaletteAction::Local(LocalAction::YankLastOutput),
    );
    push(
        "Prompt: Select Last Command Output / Agent Turn".to_string(),
        Some("Copy: O".to_string()),
        PaletteAction::Local(LocalAction::SelectLastOutput),
    );
    push(
        "Prompt: Command Output / Agent Reply History…".to_string(),
        Some("picker".to_string()),
        PaletteAction::Local(LocalAction::OutputHistory),
    );
    push(
        "Clipboard: Copy Selection".to_string(),
        d("Ctrl+Shift+C"),
        PaletteAction::Local(LocalAction::CopySelection),
    );
    push(
        "Clipboard: Paste".to_string(),
        d("Ctrl+Shift+V"),
        PaletteAction::Local(LocalAction::PasteClipboard),
    );

    // Theme, Font & Config
    push(
        "Theme: Switch Theme…".to_string(),
        Some("picker".to_string()),
        PaletteAction::SwitchThemePrompt,
    );
    push(
        "Font: Increase Size".to_string(),
        d("Ctrl+="),
        PaletteAction::Local(LocalAction::FontIncrease),
    );
    push(
        "Font: Decrease Size".to_string(),
        d("Ctrl+-"),
        PaletteAction::Local(LocalAction::FontDecrease),
    );
    push(
        "Font: Reset Size".to_string(),
        d("Ctrl+0"),
        PaletteAction::Local(LocalAction::FontReset),
    );
    push(
        "Config: Reload Configuration".to_string(),
        d("Ctrl+Shift+R"),
        PaletteAction::Local(LocalAction::ReloadConfig),
    );
    push(
        "Help: Notification History (Past Toasts)".to_string(),
        None,
        PaletteAction::Local(LocalAction::ToastHistory),
    );
    push(
        "Help: Show Diagnostics & Shortcuts".to_string(),
        d("Ctrl+Shift+O"),
        PaletteAction::Local(LocalAction::ToggleOverlay),
    );

    // User-defined declarative layouts from config.toml
    for (name, layout) in &config.layouts {
        let pane_n = layout.panes.len();
        push(
            format!("Layout: Apply `{name}`"),
            Some(format!("{pane_n} pane(s)")),
            PaletteAction::ApplyLayout(name.clone()),
        );
    }

    // User-defined `[commands.*]` from config.toml
    for named in &config.commands {
        push(
            format!("Command: Run `{}`", named.name),
            Some(named.argv.join(" ")),
            PaletteAction::RunCommand(named.name.clone()),
        );
    }

    // Actions a config.lua registered with `iskra.action`
    for (index, action) in config.lua_actions.iter().enumerate() {
        push(
            action
                .title
                .clone()
                .unwrap_or_else(|| format!("Lua: {}", action.name)),
            Some(
                configured_shortcut(leader, keys, LocalAction::RunLuaAction(index))
                    .unwrap_or_else(|| "Lua".into()),
            ),
            PaletteAction::RunLuaAction(action.name.clone()),
        );
    }

    (options, actions)
}

/// The key the config binds to `action`, as the palette shows keys: a direct chord first.
fn configured_shortcut(leader: &str, keys: &KeysConfig, action: LocalAction) -> Option<String> {
    let bound = |a: ConfigAction| config_action_to_local(a) == Some(action);
    if let Some((chord, _)) = keys.direct.iter().find(|(_, a)| bound(*a)) {
        return Some(chord.display_label());
    }
    let (key, _) = keys.leader_bindings.iter().find(|(_, a)| bound(*a))?;
    (leader != "disabled").then(|| format!("{leader} {}", key.display_label()))
}

#[cfg(test)]
mod tests {
    use iskra_config::HistorySearchConfig;

    use super::*;

    #[test]
    fn highlighted_value_follows_selection_and_filter() {
        let opt = |v: &str| WirePickOption {
            value: v.to_string(),
            label: v.to_string(),
            detail: None,
        };
        let mut modal = UiModal {
            origin: ModalOrigin::SwitchTheme,
            kind: ModalKind::Pick(PickModalState::new(
                "Switch Theme".to_string(),
                None,
                String::new(),
                vec![opt("kanagawa"), opt("nord"), opt("Dracula")],
                false,
                false,
            )),
        };
        let mods = InputMods::default();
        assert_eq!(modal.highlighted_value(), Some("kanagawa"));
        modal.handle_key(Key::ArrowDown, None, &mods);
        assert_eq!(modal.highlighted_value(), Some("nord"));
        assert!(modal.handle_scroll(1));
        assert_eq!(modal.highlighted_value(), Some("Dracula"));
        assert!(modal.paste_text("zzz"));
        assert_eq!(modal.highlighted_value(), None);
        assert_eq!(UiModal::new_session_input().highlighted_value(), None);
    }

    #[test]
    fn text_field_edits_utf8_safely() {
        let mut f = TextField::new("cześć");
        assert_eq!(f.cursor, 5);
        assert!(f.move_left());
        assert!(f.move_left());
        assert!(f.insert_str("!", 64));
        assert_eq!(f.value, "cze!ść");
        assert!(f.backspace());
        assert_eq!(f.value, "cześć");
        assert!(f.end());
        assert!(f.delete_word_back());
        assert_eq!(f.value, "");
    }

    #[test]
    fn input_modal_submits_and_cancels() {
        let config = HistorySearchConfig::default();
        let from = SearchFrom {
            config: &config,
            home: ServerId::HOME,
            several: false,
        };
        let mods = InputMods::default();
        let mut m = UiModal::from_wire(
            UiPromptId(7),
            WireUiPromptKind::Input {
                title: "Branch".to_string(),
                placeholder: Some("feat/…".to_string()),
                initial_value: "feat/".to_string(),
                confirm_label: Some("Create".to_string()),
                password: false,
                required: false,
            },
            &from,
        );
        assert_eq!(
            m.handle_key(Key::KeyA, Some("ui"), &mods),
            ModalOutcome::Redraw
        );
        assert_eq!(
            m.handle_key(Key::Enter, None, &mods),
            ModalOutcome::Submitted {
                origin: ModalOrigin::Remote(UiPromptId(7)),
                values: vec!["feat/ui".to_string()],
                indices: Vec::new(),
            }
        );
        assert_eq!(
            m.handle_key(Key::Escape, None, &mods),
            ModalOutcome::Cancelled {
                origin: ModalOrigin::Remote(UiPromptId(7)),
                reason: "escape",
            }
        );
    }

    #[test]
    fn pick_modal_supports_fuzzy_multi_and_custom_entries() {
        let config = HistorySearchConfig::default();
        let from = SearchFrom {
            config: &config,
            home: ServerId::HOME,
            several: false,
        };
        let mods = InputMods::default();
        let mut m = UiModal::from_wire(
            UiPromptId(9),
            WireUiPromptKind::Pick {
                title: "Pick items".to_string(),
                placeholder: None,
                initial_query: String::new(),
                options: vec![
                    WirePickOption {
                        value: "v1".to_string(),
                        label: "Alpha".to_string(),
                        detail: Some("first".to_string()),
                    },
                    WirePickOption {
                        value: "v2".to_string(),
                        label: "Beta".to_string(),
                        detail: Some("second".to_string()),
                    },
                ],
                allow_custom: true,
                multi: true,
            },
            &from,
        );
        // Tab checks Alpha and advances to Beta; Tab checks Beta.
        assert_eq!(m.handle_key(Key::Tab, None, &mods), ModalOutcome::Redraw);
        assert_eq!(m.handle_key(Key::Tab, None, &mods), ModalOutcome::Redraw);
        assert_eq!(
            m.handle_key(Key::Enter, None, &mods),
            ModalOutcome::Submitted {
                origin: ModalOrigin::Remote(UiPromptId(9)),
                values: vec!["v1".to_string(), "v2".to_string()],
                indices: vec![0, 1],
            }
        );

        // What was typed can be submitted, also when it matches an option.
        let mut custom = UiModal::from_wire(
            UiPromptId(10),
            WireUiPromptKind::Pick {
                title: "Branch".to_string(),
                placeholder: None,
                initial_query: "main".to_string(),
                options: vec![WirePickOption {
                    value: "feature-main-old".to_string(),
                    label: "feature-main-old".to_string(),
                    detail: None,
                }],
                allow_custom: true,
                multi: true,
            },
            &from,
        );
        assert_eq!(
            custom.handle_key(Key::ArrowDown, None, &mods),
            ModalOutcome::Redraw
        );
        assert_eq!(
            custom.handle_key(Key::Tab, None, &mods),
            ModalOutcome::None,
            "it cannot be checked"
        );
        assert_eq!(
            custom.handle_key(Key::Enter, None, &mods),
            ModalOutcome::Submitted {
                origin: ModalOrigin::Remote(UiPromptId(10)),
                values: vec!["main".to_string()],
                indices: Vec::new(),
            }
        );

        // Single-select custom fallback when nothing matches.
        let mut custom = UiModal::from_wire(
            UiPromptId(10),
            WireUiPromptKind::Pick {
                title: "Pick or type".to_string(),
                placeholder: None,
                initial_query: String::new(),
                options: vec![WirePickOption {
                    value: "main".to_string(),
                    label: "main".to_string(),
                    detail: None,
                }],
                allow_custom: true,
                multi: false,
            },
            &from,
        );
        assert_eq!(
            custom.handle_key(Key::KeyZ, Some("brand-new"), &mods),
            ModalOutcome::Redraw
        );
        assert_eq!(
            custom.handle_key(Key::Enter, None, &mods),
            ModalOutcome::Submitted {
                origin: ModalOrigin::Remote(UiPromptId(10)),
                values: vec!["brand-new".to_string()],
                indices: Vec::new(),
            }
        );
    }

    #[test]
    fn command_palette_includes_builtin_and_configured_layouts() {
        let mut config = Config::default();
        config
            .layouts
            .insert("dev".to_string(), iskra_config::LayoutSpec::default());
        let mut pal = UiModal::command_palette("Ctrl+b", &config);
        let mods = InputMods::default();
        assert_eq!(
            pal.handle_key(Key::KeyL, Some("layout dev"), &mods),
            ModalOutcome::Redraw
        );
        match pal.handle_key(Key::Enter, None, &mods) {
            ModalOutcome::Submitted {
                origin: ModalOrigin::CommandPalette(actions),
                indices,
                ..
            } => {
                assert_eq!(indices.len(), 1);
                assert_eq!(
                    actions[indices[0]],
                    PaletteAction::ApplyLayout("dev".to_string())
                );
            }
            other => panic!("expected command palette submit, got {other:?}"),
        }
    }

    #[test]
    fn command_palette_shows_the_configured_keys() {
        let mut config = Config::default();
        let chord = |spec: &str| iskra_config::parse_key_chord(spec).unwrap();
        let typed = iskra_config::LeaderKey::Typed;
        config.keys.direct = vec![
            (chord("alt+h"), ConfigAction::FocusDir(Direction::Left)),
            (chord("alt+right"), ConfigAction::None),
        ];
        config.keys.leader_bindings = vec![
            (typed('v'), ConfigAction::Split(SplitAxis::Horizontal)),
            (typed('z'), ConfigAction::ClosePane),
            (typed('R'), ConfigAction::StartRenameTab),
        ];
        let pal = UiModal::command_palette("Ctrl+b", &config);
        let ModalKind::Pick(pick) = &pal.kind else {
            panic!("expected the command palette");
        };
        let shortcut = |label: &str| {
            let option = pick.options.iter().find(|o| o.label.starts_with(label));
            option.expect(label).detail.as_deref()
        };
        assert_eq!(shortcut("Pane: Focus Left"), Some("Alt+h"));
        assert_eq!(shortcut("Pane: Focus Right"), None);
        assert_eq!(shortcut("Pane: Split Horizontal"), Some("Ctrl+b v"));
        assert_eq!(shortcut("Pane: Toggle Zoom"), None);
        assert_eq!(shortcut("Pane: Close Active Pane"), Some("Ctrl+b z"));
        assert_eq!(shortcut("Tab: Rename Tab"), Some("Ctrl+b R"));
        // Not configured: the default.
        assert_eq!(shortcut("Pane: Focus Up"), Some("Alt+Up"));
        assert_eq!(shortcut("Pane: Split Vertical"), Some("Ctrl+b \""));
        assert_eq!(shortcut("Copy: Enter Vi"), Some("Ctrl+Shift+X"));
    }

    #[test]
    fn command_palette_lists_lua_actions_by_title_with_their_key() {
        let mut config = Config {
            lua_actions: vec![
                iskra_config::NamedLuaAction {
                    name: "agent-workspace".to_string(),
                    title: Some("Workspace: Agent + Review".to_string()),
                },
                iskra_config::NamedLuaAction {
                    name: "tint".to_string(),
                    title: None,
                },
            ],
            ..Config::default()
        };
        config.keys.leader_bindings.push((
            iskra_config::LeaderKey::Typed('W'),
            ConfigAction::LuaAction(0),
        ));
        let pal = UiModal::command_palette("Ctrl+b", &config);
        let (ModalOrigin::CommandPalette(actions), ModalKind::Pick(pick)) =
            (&pal.origin, &pal.kind)
        else {
            panic!("expected the command palette");
        };
        let row = |action: &PaletteAction| {
            let i = actions.iter().position(|a| a == action).expect("listed");
            (
                pick.options[i].label.as_str(),
                pick.options[i].detail.as_deref(),
            )
        };
        assert_eq!(
            row(&PaletteAction::RunLuaAction("agent-workspace".to_string())),
            ("Workspace: Agent + Review", Some("Ctrl+b W"))
        );
        assert_eq!(
            row(&PaletteAction::RunLuaAction("tint".to_string())),
            ("Lua: tint", Some("Lua"))
        );
    }

    #[test]
    fn theme_picker_matches_active_theme_case_insensitively() {
        let catalog = vec![
            ThemeEntry {
                name: "kanagawa".to_string(),
                source: ThemeSource::Builtin,
                path: None,
            },
            ThemeEntry {
                name: "Dracula".to_string(),
                source: ThemeSource::Ghostty,
                path: None,
            },
        ];
        let modal = UiModal::theme_picker("dracula", &catalog);
        assert_eq!(modal.highlighted_value(), Some("Dracula"));
    }
}
