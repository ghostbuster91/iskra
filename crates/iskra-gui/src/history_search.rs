//! The search of the command history (ADR-0038) that a shell asks for with `Ctrl+R`.
//!
//! Pure state machine with zero I/O or Wayland dependencies. The daemons search: this says what to
//! ask which of them, and merges what they answer.

use iskra_config::{HistoryKeys, HistoryScope, HistorySearchConfig, KeyChord};
use iskra_fuzzy::Pattern;
use iskra_proto::{
    PaneId, WireHistoryEntry, WireHistoryQuery, WireHistoryScope, WireRunOutput, visible,
};
use iskra_vt::{Key, cell_width};

use crate::input::InputMods;
use crate::keys::matches_chord;
use crate::palette::{TextField, handle_text_field_key};
use crate::servers::ServerId;

/// Rows asked for. Who has not found it among these types another letter.
const LIMIT: u32 = 200;

const MAX_WORDS_CHARS: usize = 512;

/// Rows a page key moves by.
const PAGE: isize = 10;

/// What the shell that asks said about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asker {
    pub pane: PaneId,
    pub session: String,
    pub dir: String,
    pub project: Option<String>,
}

/// The window a search opens in.
#[derive(Debug)]
pub struct SearchFrom<'a> {
    pub config: &'a HistorySearchConfig,
    /// The server of the shell.
    pub home: ServerId,
    /// The window is connected to other hosts than that one's.
    pub several: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    pub server: ServerId,
    /// Its host, shown when several are searched.
    pub host: String,
    pub entry: WireHistoryEntry,
}

impl HistoryRow {
    fn is_same(&self, other: &Self) -> bool {
        self.server == other.server
            && self.entry.text == other.entry.text
            && self.entry.started_ms == other.entry.started_ms
    }
}

/// What a key does with the selected entry, besides putting it on the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryCommand {
    /// Open a split of `pane` in `dir`, with `text` on its prompt.
    Split {
        pane: PaneId,
        dir: String,
        text: String,
    },
    GoToOutput(WireRunOutput),
    Copy(String),
    Delete(String),
}

/// What became of a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryKey {
    None,
    /// Something changed, perhaps what to ask for.
    Changed,
    /// Put this on the prompt.
    Take(String),
    Command(HistoryCommand),
}

/// What one server was asked and answered.
#[derive(Debug, Clone)]
struct Part {
    server: ServerId,
    host: String,
    /// The question whose answer is awaited.
    asked: Option<Question>,
    /// The one `found` answers.
    answered: Option<Question>,
    found: Vec<WireHistoryEntry>,
}

/// Counts what was asked. An answer to another `view` is of no use any more; one to an earlier
/// `words` is shown until the next comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Question {
    view: u32,
    words: u32,
}

#[derive(Debug, Clone)]
pub struct HistorySearch {
    pub field: TextField,
    pub asker: Asker,
    /// Those that differ here, from the fewest commands to the most.
    pub scopes: Vec<HistoryScope>,
    /// The one the rows are of.
    pub scope: HistoryScope,
    /// The one the config or a key chose. What is typed is searched for here first.
    chosen: HistoryScope,
    /// The one the servers are asked about: `chosen`, or a later one when those before it have no
    /// match.
    asking: HistoryScope,
    /// Go on to the next scope when this one has no match. Not when a key has just chosen it:
    /// then it is shown empty, or the keys could not get past it.
    widens: bool,
    /// Whether the config lets it.
    may_widen: bool,
    pub failed: bool,
    pub every_run: bool,
    pub rows: Vec<HistoryRow>,
    pub selected: usize,
    /// About the last key, until the next one.
    pub notice: Option<String>,
    pub keys: HistoryKeys,
    pub question: Question,
    parts: Vec<Part>,
    /// The server of the shell that asks.
    home: ServerId,
    /// The selection was moved since the last letter, so it stays on its entry.
    moved: bool,
    /// Take the first row once the answers to what was typed are here.
    take_first: bool,
    /// The command the delete key was pressed on once.
    deleting: Option<String>,
}

impl HistorySearch {
    /// Search for what is on the line of the shell, `words`.
    pub fn new(asker: Asker, words: &str, from: &SearchFrom) -> Self {
        let SearchFrom {
            config,
            home,
            several,
        } = *from;
        let mut scopes = vec![
            HistoryScope::Directory,
            HistoryScope::Session,
            HistoryScope::Host,
        ];
        if asker.project.is_some() {
            scopes.insert(0, HistoryScope::Project);
        }
        if several {
            scopes.push(HistoryScope::AllHosts);
        }
        let scope = match config.scope {
            HistoryScope::Project if asker.project.is_none() => HistoryScope::Directory,
            HistoryScope::AllHosts if !several => HistoryScope::Host,
            scope => scope,
        };
        // A command of several lines is one line of words.
        let words: String = words
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_WORDS_CHARS)
            .collect();
        Self {
            field: TextField::new(words.trim_end()),
            asker,
            scopes,
            scope,
            chosen: scope,
            asking: scope,
            widens: config.widen_scope,
            may_widen: config.widen_scope,
            failed: false,
            every_run: false,
            rows: Vec::new(),
            selected: 0,
            notice: None,
            keys: config.keys.clone(),
            question: Question { view: 0, words: 0 },
            parts: Vec::new(),
            home,
            moved: false,
            take_first: false,
            deleting: None,
        }
    }

    pub fn query(&self) -> WireHistoryQuery {
        let dir = || self.asker.dir.clone();
        WireHistoryQuery {
            words: self.field.value.clone(),
            scope: match self.asking {
                HistoryScope::Project => WireHistoryScope::ProjectOf(dir()),
                HistoryScope::Directory => WireHistoryScope::Dir(dir()),
                HistoryScope::Session => WireHistoryScope::Session(self.asker.session.clone()),
                HistoryScope::Host | HistoryScope::AllHosts => WireHistoryScope::Everything,
            },
            failed: self.failed,
            every_run: self.every_run,
            limit: LIMIT,
        }
    }

    /// The servers to send [`Self::query`] to now, of those that are `up` with their hosts. One that
    /// has not answered yet is not asked again before it has, so typing never queues up searches.
    pub fn to_ask(&mut self, up: &[(ServerId, String)]) -> Vec<ServerId> {
        let is_up = |server: ServerId| up.iter().any(|(id, _)| *id == server);
        let lost = self.parts.iter().any(|p| !is_up(p.server));
        self.parts.retain(|p| is_up(p.server));
        if lost {
            self.settle();
        }
        let everywhere = self.asking == HistoryScope::AllHosts;
        let home = self.home;
        let searched = |server: ServerId| everywhere || server == home;
        self.parts.retain(|p| searched(p.server));
        for (server, host) in up {
            if searched(*server) && self.parts.iter().all(|p| p.server != *server) {
                self.parts.push(Part {
                    server: *server,
                    host: host.clone(),
                    asked: None,
                    answered: None,
                    found: Vec::new(),
                });
            }
        }
        let question = self.question;
        self.parts
            .iter_mut()
            .filter(|p| p.asked.is_none() && p.answered != Some(question))
            .map(|p| {
                p.asked = Some(question);
                p.server
            })
            .collect()
    }

    /// `server` answered `question`. That is of no use when it has been asked another since, as
    /// after its scope was left and entered again.
    pub fn answered(
        &mut self,
        server: ServerId,
        question: Question,
        found: Result<Vec<WireHistoryEntry>, String>,
    ) {
        let asked = |p: &&mut Part| p.server == server && p.asked == Some(question);
        let Some(part) = self.parts.iter_mut().find(asked) else {
            return;
        };
        let Some(asked) = part.asked.take_if(|asked| asked.view == self.question.view) else {
            part.asked = None;
            return;
        };
        part.answered = Some(asked);
        part.found = found.unwrap_or_else(|e| {
            self.notice = Some(e);
            // One about earlier words says nothing about those that are asked for next.
            if asked == self.question {
                self.take_first = false;
                // Whether there is a match is not known.
                self.widens = false;
            }
            Vec::new()
        });
        // What another host sends is not checked by anybody else. The shell would take only the
        // part before a NUL, which is not what the list shows.
        part.found.retain(|entry| !entry.text.contains('\0'));
        part.found.truncate(LIMIT as usize);
        self.settle();
    }

    /// List what is found by now, or go on to the next scope if that is nothing. The old rows stay
    /// until a scope has a match, so the list does not blink on the way.
    fn settle(&mut self) {
        let all_empty = !self.parts.is_empty() && self.parts.iter().all(|p| p.found.is_empty());
        if self.widens && all_empty {
            let next = self.next_widened_scope();
            if !self.is_current() {
                if next.is_some() {
                    return;
                }
            } else if let Some(next) = next {
                self.asking = next;
                self.question.view += 1;
                return;
            } else {
                // No scope has one, so it stays where it was.
                self.asking = self.chosen;
            }
        }
        self.scope = self.asking;
        self.merge();
    }

    /// The next scope to try when [`Self::asking`] has no match: none past [`HistoryScope::Host`].
    fn next_widened_scope(&self) -> Option<HistoryScope> {
        let at = self.scopes.iter().position(|s| *s == self.asking)?;
        let &next = self.scopes.get(at + 1)?;
        // What is typed goes to other hosts only when the user has chosen that scope.
        (next != HistoryScope::AllHosts).then_some(next)
    }

    /// The command to put on the prompt, once, when `Enter` was waiting for the answers that are
    /// here now.
    pub fn awaited(&mut self) -> Option<String> {
        if !self.take_first || !self.is_current() {
            return None;
        }
        self.take_first = false;
        self.notice = None;
        self.rows.first().map(|row| row.entry.text.clone())
    }

    /// Whether the rows are the answer to what is typed now.
    pub fn is_current(&self) -> bool {
        !self.parts.is_empty()
            && self
                .parts
                .iter()
                .all(|p| p.answered == Some(self.question) && p.asked.is_none())
    }

    fn merge(&mut self) {
        let selected = self.rows.get(self.selected).cloned();
        let view = self.question.view;
        self.rows = self
            .parts
            .iter()
            .filter(|p| p.answered.is_some_and(|q| q.view == view))
            .flat_map(|p| {
                p.found.iter().map(|entry| HistoryRow {
                    server: p.server,
                    host: p.host.clone(),
                    entry: entry.clone(),
                })
            })
            .collect();
        // Each server's are in this order already.
        let newest_first = Pattern::new(&self.field.value).is_empty();
        self.rows.sort_by_key(|row| {
            let score = if newest_first { 0 } else { row.entry.score };
            std::cmp::Reverse((score, row.entry.started_ms))
        });
        self.rows.truncate(LIMIT as usize);
        let same = selected
            .filter(|_| self.moved)
            .and_then(|old| self.rows.iter().position(|row| row.is_same(&old)));
        self.selected = match same {
            Some(at) => at,
            None if self.moved => self.selected.min(self.rows.len().saturating_sub(1)),
            None => 0,
        };
    }

    pub fn selected_row(&self) -> Option<&HistoryRow> {
        self.rows.get(self.selected)
    }

    /// Whether the entry is of the machine the shell runs on.
    pub fn is_local(&self, row: &HistoryRow) -> bool {
        row.server == self.home
    }

    /// Other words are searched for, from the chosen scope on.
    fn ask_words(&mut self) {
        if self.asking == self.chosen {
            self.question.words += 1;
        } else {
            self.question.view += 1;
        }
        self.asking = self.chosen;
        self.widens = self.may_widen;
        self.start_over();
    }

    /// Other runs are searched for, from the chosen scope on.
    fn ask_filtered(&mut self) {
        self.question.view += 1;
        self.asking = self.chosen;
        self.widens = self.may_widen;
        self.start_over();
    }

    /// Search in `scope`, and only there until something else is searched for.
    fn choose_scope(&mut self, scope: HistoryScope) {
        self.chosen = scope;
        self.scope = scope;
        self.ask_again();
    }

    /// Search the scope that is shown again.
    fn ask_again(&mut self) {
        self.question.view += 1;
        self.asking = self.scope;
        self.widens = false;
        self.start_over();
    }

    fn start_over(&mut self) {
        self.moved = false;
        self.take_first = false;
        self.deleting = None;
        self.selected = 0;
    }

    /// Every run of `text` was deleted. The selection moves to what takes its place.
    pub fn deleted(&mut self, text: &str, runs: u32, erased: bool) {
        let mut notice = format!("Deleted {runs} run{}", if runs == 1 { "" } else { "s" });
        notice += if erased {
            ". zsh may still have it in its own history file"
        } else {
            ". It leaves the disk once another daemon has finished reading"
        };
        self.notice = Some(notice);
        let selected = self.selected;
        self.ask_again();
        let home = self.home;
        self.rows
            .retain(|row| row.server != home || row.entry.text != text);
        self.selected = selected.min(self.rows.len().saturating_sub(1));
        self.moved = true;
    }

    pub fn insert_text(&mut self, text: &str) -> bool {
        let changed = self.field.insert_str(text, MAX_WORDS_CHARS);
        if changed {
            self.ask_words();
        }
        changed
    }

    /// Move the selection by `delta` rows, up to the first or last.
    pub fn move_selection(&mut self, delta: isize) -> bool {
        let last = self.rows.len().saturating_sub(1);
        let next = self.selected.saturating_add_signed(delta).min(last);
        let changed = next != self.selected;
        self.selected = next;
        self.moved = true;
        self.deleting = None;
        changed
    }

    pub fn take_row(&mut self, index: usize) -> HistoryKey {
        match self.rows.get(index) {
            Some(row) => HistoryKey::Take(row.entry.text.clone()),
            None => HistoryKey::None,
        }
    }

    /// Whether the key does something else than typing or moving.
    pub fn is_command(&self, key: Key, mods: &InputMods) -> bool {
        if matches!(key, Key::Enter | Key::NumpadEnter) {
            return true;
        }
        let keys = &self.keys;
        let commands = [
            &keys.scope,
            &keys.prev_scope,
            &keys.failed,
            &keys.every_run,
            &keys.split,
            &keys.output,
            &keys.copy,
            &keys.delete,
        ];
        commands
            .into_iter()
            .any(|chord| is_pressed(chord, key, mods))
    }

    pub fn handle_key(&mut self, key: Key, utf8: Option<&str>, mods: &InputMods) -> HistoryKey {
        self.notice = None;
        let deleting = std::mem::take(&mut self.deleting);
        let pressed = |chord: &[KeyChord]| is_pressed(chord, key, mods);
        let step = if pressed(&self.keys.scope) {
            Some(1)
        } else if pressed(&self.keys.prev_scope) {
            Some(self.scopes.len() - 1)
        } else {
            None
        };
        if let Some(step) = step {
            let at = self.scopes.iter().position(|s| *s == self.scope);
            let next = at.map_or(0, |i| (i + step) % self.scopes.len());
            self.choose_scope(self.scopes[next]);
            return HistoryKey::Changed;
        }
        if pressed(&self.keys.failed) {
            self.failed = !self.failed;
            self.ask_filtered();
            return HistoryKey::Changed;
        }
        if pressed(&self.keys.every_run) {
            self.every_run = !self.every_run;
            self.ask_filtered();
            return HistoryKey::Changed;
        }
        let with_entry = [
            &self.keys.split,
            &self.keys.output,
            &self.keys.copy,
            &self.keys.delete,
        ];
        if with_entry.into_iter().any(|chords| pressed(chords)) {
            return match self.command(key, mods, deleting) {
                Ok(Some(command)) => HistoryKey::Command(command),
                Ok(None) => HistoryKey::Changed,
                Err(why_not) => {
                    self.notice = Some(why_not.to_string());
                    HistoryKey::Changed
                }
            };
        }

        let ctrl = mods.ctrl && !mods.alt && !mods.logo;
        match key {
            Key::Enter | Key::NumpadEnter => {
                if !self.moved && !self.is_current() {
                    // What is shown first may not be what will be. Another host can take long, or
                    // never answer, and the user can tell whether the row is the right one.
                    let silent = self.other_hosts_awaited().join(", ");
                    if self.take_first && !silent.is_empty() && !self.rows.is_empty() {
                        return self.take_row(self.selected);
                    }
                    self.take_first = true;
                    if !silent.is_empty() {
                        self.notice = Some(if self.rows.is_empty() {
                            format!("Waiting for {silent}")
                        } else {
                            format!("Waiting for {silent}. Enter again takes what is listed")
                        });
                    }
                    return HistoryKey::Changed;
                }
                self.take_row(self.selected)
            }
            Key::ArrowDown => self.after_move(1),
            Key::ArrowUp => self.after_move(-1),
            Key::PageDown => self.after_move(PAGE),
            Key::PageUp => self.after_move(-PAGE),
            Key::KeyN | Key::KeyJ if ctrl => self.after_move(1),
            Key::KeyP | Key::KeyK if ctrl => self.after_move(-1),
            _ => {
                let before = self.field.value.clone();
                handle_text_field_key(&mut self.field, key, utf8, mods, MAX_WORDS_CHARS);
                if self.field.value != before {
                    self.ask_words();
                }
                HistoryKey::Changed
            }
        }
    }

    /// The other hosts whose answer is missing, when that of the shell's own is here.
    fn other_hosts_awaited(&self) -> Vec<&str> {
        let missing = |p: &&Part| p.answered != Some(self.question);
        if self
            .parts
            .iter()
            .filter(missing)
            .any(|p| p.server == self.home)
        {
            return Vec::new();
        }
        let missing = self.parts.iter().filter(missing);
        missing.map(|p| p.host.as_str()).collect()
    }

    fn after_move(&mut self, delta: isize) -> HistoryKey {
        self.move_selection(delta);
        HistoryKey::Changed
    }

    /// What the key does with the selected entry, or why it does nothing. `None`: it waits for the
    /// key to be pressed again.
    fn command(
        &mut self,
        key: Key,
        mods: &InputMods,
        deleting: Option<String>,
    ) -> Result<Option<HistoryCommand>, &'static str> {
        let Some(row) = self.rows.get(self.selected) else {
            return Err("Nothing is selected");
        };
        let entry = &row.entry;
        let text = entry.text.clone();
        let pressed = |chord: &[KeyChord]| is_pressed(chord, key, mods);
        if pressed(&self.keys.copy) {
            return Ok(Some(HistoryCommand::Copy(text)));
        }
        if !self.is_local(row) {
            return Err("That entry is of another host");
        }
        if pressed(&self.keys.split) {
            let dir = entry.dir.clone().ok_or("Where it ran is not known")?;
            let pane = self.asker.pane;
            return Ok(Some(HistoryCommand::Split { pane, dir, text }));
        }
        if pressed(&self.keys.output) {
            let output = entry.output.clone();
            let output = output.ok_or("Its output is not in any pane now")?;
            return Ok(Some(HistoryCommand::GoToOutput(output)));
        }
        // The list can have changed since the first press.
        if deleting.as_ref() == Some(&text) {
            return Ok(Some(HistoryCommand::Delete(text)));
        }
        self.deleting = Some(text);
        // The selection must not move to another entry between the two presses.
        self.moved = true;
        let again = self
            .keys
            .delete
            .iter()
            .find(|chord| matches_chord(chord, key, mods))
            .map(KeyChord::display_label)
            .unwrap_or_default();
        self.notice = Some(format!("{again} again deletes every run of this command"));
        Ok(None)
    }

    /// The scopes as the header names them, and whether each is the one searched.
    pub fn scope_labels(&self) -> Vec<(String, bool)> {
        self.scopes
            .iter()
            .map(|&scope| {
                let project = self.asker.project.as_deref();
                let label = match scope {
                    HistoryScope::Project => format!("project {}", last_name(project)),
                    HistoryScope::Directory => {
                        format!("directory {}", last_name(Some(&self.asker.dir)))
                    }
                    HistoryScope::Session => format!("session {}", self.asker.session),
                    HistoryScope::Host => "this host".to_string(),
                    HistoryScope::AllHosts => "all hosts".to_string(),
                };
                (label, scope == self.scope)
            })
            .collect()
    }

    /// Whether the rows are from a later scope because the chosen one had no match.
    pub fn widened(&self) -> bool {
        self.scope != self.chosen
    }

    /// How many rows there are, and what is left out or listed apart. The number is first, since
    /// the end is cut in a narrow window.
    pub fn counts(&self) -> String {
        let shown = self.rows.len();
        let more = if shown == LIMIT as usize { "+" } else { "" };
        let widened = match self.chosen {
            _ if !self.widened() => "",
            HistoryScope::Project => " · none in project",
            HistoryScope::Directory => " · none in directory",
            HistoryScope::Session => " · none in session",
            // The search does not go on from these.
            HistoryScope::Host | HistoryScope::AllHosts => "",
        };
        let failed = if self.failed { " · failed only" } else { "" };
        let every_run = if self.every_run { " · every run" } else { "" };
        format!("{shown}{more}{widened}{failed}{every_run}")
    }

    /// What a row says after its command: how many runs it stands for, and its host.
    pub fn note(&self, row: &HistoryRow) -> String {
        let runs = (row.entry.runs > 1).then(|| format!("×{}", row.entry.runs));
        let host = (self.scope == HistoryScope::AllHosts).then(|| cut_to_cells(&row.host, 16));
        let notes: Vec<String> = runs.into_iter().chain(host).collect();
        notes.join("  ")
    }

    /// Of a row with room for `cells`, how many its command can take.
    pub fn command_cells(&self, row: &HistoryRow, cells: usize) -> usize {
        match self.note(row) {
            note if note.is_empty() => cells,
            note => cells.saturating_sub(cells_of(&note) + 2),
        }
    }

    /// Where the selected entry ran, and what else is known about it.
    pub fn detail(&self) -> String {
        let Some(row) = self.selected_row() else {
            return String::new();
        };
        let entry = &row.entry;
        let mut parts = Vec::new();
        let dir = entry.dir.as_ref();
        parts.extend(dir.map(|dir| format!("in {}", visible(dir).collect::<String>())));
        parts.extend(entry.session.as_ref().map(|name| format!("session {name}")));
        if entry.runs > 1 {
            parts.push(format!("{} runs", entry.runs));
        }
        if self.scope == HistoryScope::AllHosts {
            parts.push(format!("on {}", row.host));
        }
        parts.join(" · ")
    }

    /// The whole text of the selected entry in lines of `cells`, at most `max` of them; nothing
    /// when its row, with room for `row_cells`, shows all of it.
    pub fn preview(&self, row_cells: usize, cells: usize, max: usize) -> Vec<String> {
        let Some(row) = self.selected_row() else {
            return Vec::new();
        };
        let text = &row.entry.text;
        let room = self.command_cells(row, row_cells);
        let mut taken = 0;
        let fits = visible(text).all(|c| {
            taken += cell_width(c);
            taken <= room
        });
        if !text.contains('\n') && fits {
            return Vec::new();
        }
        let mut lines = text.lines().flat_map(|line| {
            // An empty line is one, too.
            let mut lines = vec![String::new()];
            let mut taken = 0;
            for c in visible(line) {
                let width = cell_width(c);
                if taken + width > cells.max(2) {
                    if lines.len() > max {
                        break;
                    }
                    lines.push(String::new());
                    taken = 0;
                }
                taken += width;
                if let Some(last) = lines.last_mut() {
                    last.push(c);
                }
            }
            lines
        });
        let mut shown: Vec<String> = lines.by_ref().take(max).collect();
        if lines.next().is_some()
            && let Some(last) = shown.last_mut()
        {
            *last = "…".to_string();
        }
        shown
    }

    /// The keys for the selected entry, and those for the list.
    pub fn hints(&self) -> [String; 2] {
        // One without a key is not named.
        let hint = |chord: &[KeyChord], what: &str| {
            let chord = chord.first()?;
            Some(format!("{} {what}", chord.display_label()))
        };
        let keys = &self.keys;
        let mut entry = vec![Some("Enter use".to_string())];
        if let Some(row) = self.selected_row() {
            let local = self.is_local(row);
            if local && row.entry.output.is_some() {
                entry.push(hint(&keys.output, "its output"));
            }
            if local && row.entry.dir.is_some() {
                entry.push(hint(&keys.split, "split there"));
            }
            entry.push(hint(&keys.copy, "copy"));
            if local {
                entry.push(hint(&keys.delete, "delete"));
            }
        }
        let every_run = if self.every_run {
            "one row each"
        } else {
            "every run"
        };
        let failed = if self.failed { "all" } else { "failed only" };
        let list = [
            hint(&keys.scope, "next scope"),
            hint(&keys.prev_scope, "previous"),
            hint(&keys.failed, failed),
            hint(&keys.every_run, every_run),
            Some("Esc cancel".to_string()),
        ];
        let line = |hints: &[Option<String>]| {
            let hints: Vec<&str> = hints.iter().flatten().map(String::as_str).collect();
            hints.join(" · ")
        };
        [line(&entry), line(&list)]
    }

    /// What to say in place of rows.
    pub fn empty_message(&self) -> &'static str {
        if self.is_current() {
            "No command matches"
        } else {
            "Searching…"
        }
    }
}

/// Whether the key press is one of the chords.
fn is_pressed(chords: &[KeyChord], key: Key, mods: &InputMods) -> bool {
    chords.iter().any(|chord| matches_chord(chord, key, mods))
}

/// How many cells `text` takes.
pub fn cells_of(text: &str) -> usize {
    text.chars().map(cell_width).sum()
}

/// `text`, or its start and an ellipsis if it does not fit in `cells`.
pub fn cut_to_cells(text: &str, cells: usize) -> String {
    cut_chars_to_cells(text.chars(), cells)
}

/// The same for a text that is made as it is read, and no further than it takes.
pub fn cut_chars_to_cells(text: impl Iterator<Item = char>, cells: usize) -> String {
    let mut cut = String::new();
    let mut taken = 0;
    // Of `cut`, with room for the ellipsis left.
    let mut end = 0;
    for c in text {
        taken += cell_width(c);
        if taken > cells {
            cut.truncate(end);
            if cells > 0 {
                cut.push('…');
            }
            break;
        }
        cut.push(c);
        if taken < cells {
            end = cut.len();
        }
    }
    cut
}

/// `text` in lines of at most `cells`, broken at blanks, and inside a word that is longer.
pub fn wrap_to_cells(text: &str, cells: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_end();
        loop {
            let mut taken = 0;
            let over = rest.char_indices().find(|(_, c)| {
                taken += cell_width(*c);
                taken > cells
            });
            let Some((over, _)) = over else {
                lines.push(rest.to_string());
                break;
            };
            // The blank may be the one that is over.
            let blank = rest
                .char_indices()
                .take_while(|(at, _)| *at <= over)
                .filter(|(at, c)| c.is_whitespace() && !rest[..*at].trim().is_empty())
                .last();
            // One character at least, however wide.
            let first = rest.chars().next().map_or(0, char::len_utf8);
            let end = blank.map_or(over.max(first), |(at, _)| at);
            lines.push(rest[..end].trim_end().to_string());
            rest = rest[end..].trim_start();
            if rest.is_empty() {
                break;
            }
        }
    }
    lines
}

/// The last name of a path.
fn last_name(path: Option<&str>) -> &str {
    let path = path.unwrap_or_default();
    match path.trim_end_matches('/').rsplit('/').next() {
        Some("") | None => path,
        Some(name) => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_wrapped_at_blanks_and_a_long_word_inside_it() {
        assert_eq!(
            wrap_to_cells("Deploy to prod now?\n\n  - yes, all", 10),
            ["Deploy to", "prod now?", "", "  - yes,", "all"]
        );
        assert_eq!(
            wrap_to_cells("one abcdefghijkl z", 5),
            ["one", "abcde", "fghij", "kl z"]
        );
        assert_eq!(wrap_to_cells("12345 7890", 5), ["12345", "7890"]);
        assert_eq!(wrap_to_cells("日本語 日", 5), ["日本", "語 日"]);
        assert_eq!(wrap_to_cells("日本", 1), ["日", "本"]);
        assert!(wrap_to_cells("", 5).is_empty());
    }

    const HOME: ServerId = ServerId::HOME;

    fn entry(text: &str, started_ms: i64, score: i32) -> WireHistoryEntry {
        WireHistoryEntry {
            text: text.to_string(),
            host: String::new(),
            dir: None,
            project: None,
            session: None,
            started_ms: Some(started_ms),
            duration_ms: None,
            exit: None,
            runs: 1,
            score,
            output: None,
        }
    }

    fn search(words: &str, several: bool) -> HistorySearch {
        let asker = Asker {
            pane: PaneId(1),
            session: "work".to_string(),
            dir: "/src/app".to_string(),
            project: None,
        };
        let config = HistorySearchConfig::default();
        let from = SearchFrom {
            config: &config,
            home: HOME,
            several,
        };
        HistorySearch::new(asker, words, &from)
    }

    fn press(search: &mut HistorySearch, key: Key, text: Option<&str>) -> HistoryKey {
        search.handle_key(key, text, &InputMods::default())
    }

    /// `server` answers what it was asked last.
    fn answer(
        search: &mut HistorySearch,
        server: ServerId,
        found: Result<Vec<WireHistoryEntry>, String>,
    ) {
        let part = search.parts.iter().find(|p| p.server == server);
        let question = part.and_then(|p| p.asked).expect("a question");
        search.answered(server, question, found);
    }

    fn texts(search: &HistorySearch) -> Vec<&str> {
        search.rows.iter().map(|r| r.entry.text.as_str()).collect()
    }

    #[test]
    fn enter_waits_for_the_answer_to_what_was_typed() {
        let up = [(HOME, "here".to_string())];
        let mut s = search("", false);
        assert_eq!(s.scope, HistoryScope::Directory, "outside of a repository");
        assert_eq!(s.to_ask(&up), [HOME]);
        press(&mut s, Key::KeyL, Some("l"));
        assert_eq!(s.to_ask(&up), [], "one search at a time");

        // The answer to nothing typed is shown, but not taken.
        assert_eq!(press(&mut s, Key::Enter, None), HistoryKey::Changed);
        answer(&mut s, HOME, Ok(vec![entry("rm -r x", 9, 0)]));
        assert_eq!(s.awaited(), None);
        assert_eq!(texts(&s), ["rm -r x"]);
        assert_eq!(s.to_ask(&up), [HOME]);
        assert_eq!(s.query().words, "l");
        answer(&mut s, HOME, Ok(vec![entry("ls", 1, 5)]));
        assert_eq!(s.awaited().as_deref(), Some("ls"));

        // A row that was moved to is the one that is meant, and stays it.
        let two = || Ok(vec![entry("ls", 3, 5), entry("ls -l", 2, 4)]);
        press(&mut s, Key::KeyS, Some("s"));
        s.to_ask(&up);
        answer(&mut s, HOME, two());
        press(&mut s, Key::ArrowDown, None);
        assert_eq!(
            press(&mut s, Key::Enter, None),
            HistoryKey::Take("ls -l".to_string())
        );

        // An answer from before the scope changed is of no use.
        press(&mut s, Key::KeyX, Some("x"));
        s.to_ask(&up);
        let ctrl = InputMods {
            ctrl: true,
            ..InputMods::default()
        };
        s.handle_key(Key::KeyR, None, &ctrl);
        assert_eq!(s.scope, HistoryScope::Session);
        answer(&mut s, HOME, Ok(vec![entry("old", 1, 1)]));
        assert_ne!(texts(&s), ["old"]);
        assert_eq!(s.to_ask(&up), [HOME]);
    }

    #[test]
    fn answers_of_several_hosts_are_one_list() {
        let other = ServerId(7);
        let up = [(HOME, "here".to_string()), (other, "there".to_string())];
        let mut s = search("l", true);
        assert_eq!(s.to_ask(&up), [HOME], "only its own host, at first");
        s.choose_scope(HistoryScope::AllHosts);
        answer(&mut s, HOME, Ok(Vec::new()));
        assert_eq!(s.to_ask(&up), [HOME, other]);
        answer(
            &mut s,
            HOME,
            Ok(vec![entry("ls", 1, 9), entry("tail", 8, 1)]),
        );
        assert!(!s.is_current());
        answer(&mut s, other, Ok(vec![entry("less", 5, 4)]));
        assert!(s.is_current());
        assert_eq!(texts(&s), ["ls", "less", "tail"]);

        // What is of another host can only be used and copied.
        s.move_selection(1);
        assert_eq!(s.selected_row().map(|r| r.host.as_str()), Some("there"));
        let alt = InputMods {
            alt: true,
            ..InputMods::default()
        };
        assert_eq!(s.handle_key(Key::KeyD, None, &alt), HistoryKey::Changed);
        assert_eq!(s.notice.as_deref(), Some("That entry is of another host"));
        assert_eq!(
            s.handle_key(Key::KeyC, None, &alt),
            HistoryKey::Command(HistoryCommand::Copy("less".to_string()))
        );

        // Without words the newest is first. A host that is lost is not waited for.
        s.field.clear();
        s.ask_words();
        s.to_ask(&up);
        answer(
            &mut s,
            HOME,
            Ok(vec![entry("tail", 8, 1), entry("ls", 1, 9)]),
        );
        assert!(!s.is_current());
        assert_eq!(s.to_ask(&up[..1]), []);
        assert!(s.is_current());
        assert_eq!(texts(&s), ["tail", "ls"], "its rows are gone, too");
    }

    #[test]
    fn an_answer_from_before_the_scope_was_left_is_not_that_to_a_later_question() {
        let other = ServerId(7);
        let up = [(HOME, "here".to_string()), (other, "there".to_string())];
        let ctrl = InputMods {
            ctrl: true,
            ..InputMods::default()
        };
        let mut s = search("", true);
        s.choose_scope(HistoryScope::AllHosts);
        assert_eq!(s.to_ask(&up), [HOME, other]);
        let early = s.question;
        s.handle_key(Key::KeyR, None, &ctrl);
        s.to_ask(&up);
        press(&mut s, Key::KeyL, Some("l"));
        while s.scope != HistoryScope::AllHosts {
            s.handle_key(Key::KeyR, None, &ctrl);
        }
        assert_eq!(s.to_ask(&up), [other], "this host still answers the last");
        s.answered(other, early, Ok(vec![entry("make", 9, 0)]));
        assert!(texts(&s).is_empty());
        answer(&mut s, other, Ok(vec![entry("less", 5, 4)]));
        assert_eq!(texts(&s), ["less"]);
    }

    #[test]
    fn a_scope_without_a_match_gives_way_to_the_next_that_has_one() {
        let other = ServerId(7);
        let up = [(HOME, "here".to_string()), (other, "there".to_string())];
        let ctrl = |shift: bool| InputMods {
            ctrl: true,
            shift,
            ..InputMods::default()
        };
        let none = || Ok(Vec::new());
        let mut s = search("l", true);
        s.to_ask(&up);
        answer(&mut s, HOME, Ok(vec![entry("ls", 1, 9)]));

        // What was listed stays, with its scope, until there is something else to list. An Enter
        // waits for that.
        press(&mut s, Key::KeyE, Some("e"));
        s.to_ask(&up);
        assert_eq!(press(&mut s, Key::Enter, None), HistoryKey::Changed);
        answer(&mut s, HOME, none());
        assert_eq!(s.awaited(), None);
        assert_eq!((s.scope, texts(&s)), (HistoryScope::Directory, vec!["ls"]));
        assert_eq!(s.to_ask(&up), [HOME]);
        let session = WireHistoryScope::Session("work".to_string());
        assert_eq!(s.query().scope, session);
        answer(&mut s, HOME, Ok(vec![entry("less", 1, 9)]));
        assert_eq!((s.scope, texts(&s)), (HistoryScope::Session, vec!["less"]));
        assert!(s.widened());
        assert_eq!(s.counts(), "1 · none in directory");
        assert_eq!(s.awaited().as_deref(), Some("less"));

        // Typing faster than the daemon answers does not blink the widened list empty.
        press(&mut s, Key::KeyS, Some("s"));
        assert_eq!(s.to_ask(&up), [HOME]);
        let earlier = s.question;
        press(&mut s, Key::KeyS, Some("s"));
        s.answered(HOME, earlier, none());
        assert_eq!((s.scope, texts(&s)), (HistoryScope::Session, vec!["less"]));
        assert_eq!(s.to_ask(&up), [HOME]);
        answer(&mut s, HOME, none());
        assert_eq!(s.to_ask(&up), [HOME]);
        answer(&mut s, HOME, Ok(vec![entry("less", 1, 9)]));
        assert_eq!((s.scope, texts(&s)), (HistoryScope::Session, vec!["less"]));

        // An error about earlier words does not keep the later ones, or their Enter, from it.
        press(&mut s, Key::KeyS, Some("s"));
        assert_eq!(s.to_ask(&up), [HOME]);
        press(&mut s, Key::KeyS, Some("s"));
        assert_eq!(press(&mut s, Key::Enter, None), HistoryKey::Changed);
        answer(&mut s, HOME, Err("locked".to_string()));
        assert_eq!(s.to_ask(&up), [HOME]);
        answer(&mut s, HOME, none());
        assert_eq!(s.to_ask(&up), [HOME]);
        answer(&mut s, HOME, Ok(vec![entry("less", 1, 9)]));
        assert_eq!((s.scope, texts(&s)), (HistoryScope::Session, vec!["less"]));
        assert_eq!(s.awaited().as_deref(), Some("less"));

        // Other words are searched for from the chosen scope on. With no match anywhere it stays
        // there, and has not asked the other hosts.
        press(&mut s, Key::KeyX, Some("x"));
        let dir = WireHistoryScope::Dir("/src/app".to_string());
        assert_eq!(s.query().scope, dir);
        for _ in [
            HistoryScope::Directory,
            HistoryScope::Session,
            HistoryScope::Host,
        ] {
            assert_eq!(s.to_ask(&up), [HOME]);
            answer(&mut s, HOME, none());
        }
        assert!(s.is_current() && s.rows.is_empty());
        assert!(!s.widened());
        assert_eq!(s.counts(), "0");
        assert_eq!(s.scope, HistoryScope::Directory);
        assert_eq!(s.to_ask(&up), []);

        // One that a key chose is shown empty, both ways, until something is typed.
        s.handle_key(Key::KeyR, None, &ctrl(false));
        s.to_ask(&up);
        answer(&mut s, HOME, none());
        assert!(s.is_current());
        assert_eq!(s.scope, HistoryScope::Session);
        s.handle_key(Key::KeyR, None, &ctrl(true));
        s.to_ask(&up);
        answer(&mut s, HOME, none());
        assert!(s.is_current());
        assert_eq!(s.scope, HistoryScope::Directory);
        press(&mut s, Key::Backspace, None);
        s.to_ask(&up);
        answer(&mut s, HOME, none());
        assert!(!s.is_current());

        // An error does not say that there is no match.
        s.to_ask(&up);
        answer(&mut s, HOME, Err("locked".to_string()));
        assert!(s.is_current());
        assert_eq!(s.scope, HistoryScope::Session);
        assert_eq!(s.notice.as_deref(), Some("locked"));
    }

    #[test]
    fn with_widen_scope_off_a_search_stays_in_its_scope() {
        let up = [(HOME, "here".to_string())];
        let mut s = search("x", false);
        (s.widens, s.may_widen) = (false, false);
        s.to_ask(&up);
        answer(&mut s, HOME, Ok(Vec::new()));
        press(&mut s, Key::KeyY, Some("y"));
        s.to_ask(&up);
        answer(&mut s, HOME, Ok(Vec::new()));
        assert!(s.is_current());
        assert_eq!(s.scope, HistoryScope::Directory);
    }

    #[test]
    fn a_delete_takes_the_key_twice_on_the_same_command() {
        let up = [(HOME, "here".to_string())];
        let alt = InputMods {
            alt: true,
            ..InputMods::default()
        };
        let mut s = search("", false);
        s.to_ask(&up);
        answer(
            &mut s,
            HOME,
            Ok(vec![entry("typo", 9, 0), entry("make", 8, 0)]),
        );
        s.handle_key(Key::KeyF, None, &alt);
        s.to_ask(&up);
        assert_eq!(s.handle_key(Key::KeyD, None, &alt), HistoryKey::Changed);
        // The list without it comes between the two.
        answer(
            &mut s,
            HOME,
            Ok(vec![entry("ls", 7, 0), entry("make", 6, 0)]),
        );
        assert_eq!(s.handle_key(Key::KeyD, None, &alt), HistoryKey::Changed);
        assert_eq!(
            s.handle_key(Key::KeyD, None, &alt),
            HistoryKey::Command(HistoryCommand::Delete("ls".to_string()))
        );
        s.deleted("ls", 1, true);
        assert_eq!(texts(&s), ["make"], "gone before the next answer");

        // With several delete keys, the notice names the one pressed.
        let ctrl = InputMods {
            ctrl: true,
            ..InputMods::default()
        };
        s.keys
            .delete
            .push(iskra_config::parse_key_chord("ctrl+d").expect("chord"));
        assert_eq!(s.handle_key(Key::KeyD, None, &ctrl), HistoryKey::Changed);
        assert_eq!(
            s.notice.as_deref(),
            Some("Ctrl+d again deletes every run of this command")
        );
    }

    #[test]
    fn the_hints_name_the_first_key_of_each() {
        let [_, list] = search("", false).hints();
        assert!(
            list.starts_with("Tab next scope · Shift+Tab previous"),
            "{list}"
        );
    }

    #[test]
    fn a_command_with_a_nul_is_not_listed() {
        let up = [(HOME, "here".to_string())];
        let mut s = search("", false);
        s.to_ask(&up);
        let found = vec![entry("ls\0rm", 9, 0), entry("ls", 8, 0)];
        answer(&mut s, HOME, Ok(found));
        assert_eq!(texts(&s), ["ls"]);
    }

    #[test]
    fn a_second_enter_does_not_wait_for_another_host() {
        let other = ServerId(7);
        let up = [(HOME, "here".to_string()), (other, "there".to_string())];
        let mut s = search("l", true);
        s.choose_scope(HistoryScope::AllHosts);
        s.to_ask(&up);
        // Not before the shell's own host has answered: that is fast, or nothing works.
        assert_eq!(press(&mut s, Key::Enter, None), HistoryKey::Changed);
        assert_eq!(s.notice, None);
        assert_eq!(press(&mut s, Key::Enter, None), HistoryKey::Changed);
        answer(&mut s, HOME, Ok(vec![entry("ls", 1, 9)]));
        assert_eq!(s.awaited(), None);

        press(&mut s, Key::KeyS, Some("s"));
        s.to_ask(&up);
        answer(&mut s, HOME, Ok(vec![entry("ls", 1, 9)]));
        assert_eq!(press(&mut s, Key::Enter, None), HistoryKey::Changed);
        let notice = s.notice.as_deref();
        let want = "Waiting for there. Enter again takes what is listed";
        assert_eq!(notice, Some(want));
        assert!(s.is_command(Key::Enter, &InputMods::default()), "no repeat");
        let taken = press(&mut s, Key::Enter, None);
        assert_eq!(taken, HistoryKey::Take("ls".to_string()));
    }

    #[test]
    fn a_host_that_is_lost_takes_its_rows_and_is_not_waited_for() {
        let other = ServerId(7);
        let up = [(HOME, "here".to_string()), (other, "there".to_string())];
        let mut s = search("l", true);
        s.choose_scope(HistoryScope::AllHosts);
        s.to_ask(&up);
        answer(&mut s, other, Ok(vec![entry("less", 5, 4)]));
        answer(&mut s, HOME, Ok(vec![entry("ls", 1, 9)]));
        press(&mut s, Key::KeyS, Some("s"));
        s.to_ask(&up);
        answer(&mut s, HOME, Ok(vec![entry("ls", 1, 9)]));
        press(&mut s, Key::Enter, None);
        assert_eq!(s.awaited(), None);
        assert_eq!(s.to_ask(&up[..1]), []);
        assert_eq!(texts(&s), ["ls"]);
        assert_eq!(s.awaited().as_deref(), Some("ls"));
    }

    #[test]
    fn the_preview_shows_every_line_and_control_character() {
        let up = [(HOME, "here".to_string())];
        let mut s = search("", false);
        s.to_ask(&up);
        answer(
            &mut s,
            HOME,
            Ok(vec![entry("echo a\n\necho \u{1b}b", 1, 1)]),
        );
        assert_eq!(s.preview(80, 80, 5), ["echo a", "", "echo \\u{1b}b"]);
        assert_eq!(s.preview(80, 4, 3), ["echo", " a", "…"]);

        // One that is cut in its row, which a count and letters two cells wide make sooner.
        let mut preview = |text: &str, runs: u32, row_cells: usize, cells: usize| {
            s.ask_again();
            s.to_ask(&up);
            let entry = WireHistoryEntry {
                runs,
                ..entry(text, 1, 1)
            };
            answer(&mut s, HOME, Ok(vec![entry]));
            s.preview(row_cells, cells, 5)
        };
        assert!(preview("echo", 1, 4, 80).is_empty());
        assert_eq!(preview("echo", 12, 8, 80), ["echo"]);
        assert!(preview("echo", 12, 9, 80).is_empty());
        assert_eq!(preview("漢字漢字", 1, 7, 5), ["漢字", "漢字"]);
        assert!(preview("漢字漢字", 1, 8, 5).is_empty());
        assert_eq!(preview("\u{1b}", 1, 5, 80), ["\\u{1b}"]);
    }

    #[test]
    fn a_text_is_cut_by_the_cells_it_takes() {
        for (text, cells, want) in [
            ("abc", 3, "abc"),
            ("abcd", 3, "ab…"),
            ("漢字", 4, "漢字"),
            ("漢字", 3, "漢…"),
            ("漢字", 2, "…"),
            ("e\u{301}e\u{301}", 2, "e\u{301}e\u{301}"),
            ("ab", 0, ""),
        ] {
            assert_eq!(cut_to_cells(text, cells), want, "{text} in {cells}");
        }
    }
}
