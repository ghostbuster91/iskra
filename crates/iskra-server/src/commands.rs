//! When the commands of a pane's shell ran (ADR-0035): the time, outcome and tracked row of each
//! one the shell marked with `OSC 133`, and which of them a client was last sent.

use std::collections::VecDeque;

use iskra_proto::{WireCommandOutcome, WireCommandTime};
use iskra_vt::{ExtractMode, MarkId, Terminal};

/// Commands remembered per pane. Each holds one of the terminal's `MAX_TRACKED_MARKS`.
const MAX_COMMANDS: usize = 500;

struct Command {
    /// The first row of its prompt that shows anything.
    row: MarkId,
    prompt: Prompt,
    started_ms: u64,
    outcome: WireCommandOutcome,
}

/// How to tell that a command's prompt was wiped off the screen.
enum Prompt {
    /// The shell announced it, `lead` rows above the command's row, and that row is no longer
    /// where a prompt starts.
    Announced { lead: u64 },
    /// It was drawn again after the screen was wiped, and the command's row says something else.
    Redrawn { text: String },
}

#[derive(Default)]
pub(crate) struct PaneCommands {
    /// Where the prompt now shown starts.
    prompt: Option<MarkId>,
    /// Oldest first, and so from top to bottom.
    list: VecDeque<Command>,
    /// Changes with `list`, for a view of the scrollback, which is not rebuilt for every output.
    version: u64,
    /// What the clients that follow the pane were sent.
    pub(crate) sent: SentTimes,
}

impl PaneCommands {
    /// The shell starts a prompt on the row of `mark`.
    pub(crate) fn prompt_started(&mut self, term: &mut Terminal, mark: Option<MarkId>) {
        // Without a mark (e.g. an alternate-screen app emitting OSC 133), leave the primary
        // screen's running command alone.
        let Some(mark) = mark else { return };
        self.end_running(WireCommandOutcome::Unknown);
        if let Some(old) = self.prompt.replace(mark) {
            term.release_mark(old);
        }
        if let Some(row) = term.mark_row(mark) {
            self.drop_from(term, row);
            self.drop_wiped(term, false);
        }
    }

    /// A command starts running, with the cursor on the row of `cursor`.
    pub(crate) fn started(&mut self, term: &mut Terminal, cursor: Option<MarkId>, now_ms: u64) {
        let Some(cursor) = cursor else { return };
        self.end_running(WireCommandOutcome::Unknown);
        self.check_prompt(term);
        let prompt = self.prompt.take();
        let cursor_row = term.mark_row(cursor);
        let place = cursor_row.map(|cursor_row| match prompt.and_then(|m| term.mark_row(m)) {
            Some(top) if top <= cursor_row => {
                let row = first_row_with_text(term, top, cursor_row);
                (row, Prompt::Announced { lead: row - top })
            }
            _ => {
                let row = cursor_row.saturating_sub(1);
                let text = row_text(term, row);
                (row, Prompt::Redrawn { text })
            }
        });
        for mark in [prompt, Some(cursor)].into_iter().flatten() {
            term.release_mark(mark);
        }
        let Some((row, prompt)) = place else { return };
        self.drop_from(term, row);
        // Rows that left the scrollback, and more commands than are kept.
        while let Some(oldest) = self.list.front()
            && (self.list.len() >= MAX_COMMANDS || term.mark_row(oldest.row).is_none())
        {
            term.release_mark(oldest.row);
            self.list.pop_front();
        }
        if let Some(mark) = term.mark_screen_row(row) {
            self.list.push_back(Command {
                row: mark,
                prompt,
                started_ms: now_ms,
                outcome: WireCommandOutcome::Running,
            });
            self.version += 1;
        }
    }

    /// The command that was running ended.
    pub(crate) fn finished(&mut self, exit_code: Option<i32>, duration_ms: u64) {
        self.end_running(WireCommandOutcome::Finished {
            duration_ms,
            exit_code,
        });
    }

    /// The terminal was reset: its rows are gone.
    pub(crate) fn clear(&mut self, term: &mut Terminal) {
        for mark in self.list.drain(..).map(|c| c.row).chain(self.prompt.take()) {
            term.release_mark(mark);
        }
        self.version += 1;
    }

    fn end_running(&mut self, outcome: WireCommandOutcome) {
        if let Some(last) = self.list.back_mut()
            && last.outcome == WireCommandOutcome::Running
        {
            last.outcome = outcome;
            self.version += 1;
        }
    }

    /// Forget the commands at `row` and below it: something else is written there now, since the
    /// screen was cleared. Rows only grow from one command to the next otherwise.
    fn drop_from(&mut self, term: &mut Terminal, row: u64) {
        while let Some(last) = self.list.back()
            && term.mark_row(last.row).is_none_or(|r| r >= row)
        {
            term.release_mark(last.row);
            self.list.pop_back();
            self.version += 1;
        }
    }

    /// Notice that the screen was wiped at the prompt (Ctrl+L), which the shell does not announce.
    /// To be called before [`Self::visible`] on the live screen.
    pub(crate) fn check_prompt(&mut self, term: &mut Terminal) {
        if let Some(prompt) = self.prompt
            && term.mark_starts_prompt(prompt) == Some(false)
        {
            self.prompt = None;
            term.release_mark(prompt);
            self.drop_wiped(term, true);
        }
    }

    /// Forget the commands on the live screen whose row was wiped. Rows in the scrollback do not
    /// change.
    fn drop_wiped(&mut self, term: &mut Terminal, prompt_wiped: bool) {
        let on_screen = self
            .list
            .iter()
            .rev()
            .take_while(|c| term.mark_viewport_row(c.row).is_some())
            .count();
        for i in (self.list.len() - on_screen..self.list.len()).rev() {
            let command = &self.list[i];
            let intact = term
                .mark_row(command.row)
                .is_some_and(|row| match &command.prompt {
                    Prompt::Announced { lead } => starts_prompt(term, row.saturating_sub(*lead)),
                    Prompt::Redrawn { text } => {
                        !prompt_wiped && same_row(text, &row_text(term, row))
                    }
                });
            if !intact {
                term.release_mark(command.row);
                self.list.remove(i);
                self.version += 1;
            }
        }
    }

    /// The commands whose row is in the terminal's viewport, newest first. Stops at the first one
    /// above it, so a pane at its live screen looks at those it shows and one more.
    pub(crate) fn visible(&self, term: &Terminal) -> VisibleTimes {
        let mut times = Vec::new();
        if !self.list.is_empty() {
            let rows = u32::try_from(term.scrollbar().len).unwrap_or(u32::MAX);
            for command in self.list.iter().rev() {
                let Some(row) = term.mark_viewport_row(command.row) else {
                    break;
                };
                if row < rows
                    && let Ok(row) = u16::try_from(row)
                {
                    times.push(WireCommandTime {
                        row,
                        started_ms: command.started_ms,
                        outcome: command.outcome,
                    });
                }
            }
        }
        VisibleTimes {
            times,
            version: self.version,
        }
    }
}

fn starts_prompt(term: &Terminal, row: u64) -> bool {
    term.prompt_row_in_range(row, row).is_some()
}

fn row_text(term: &Terminal, row: u64) -> String {
    let text = term.extract_screen_range(row, 0, row, u16::MAX, ExtractMode::Line);
    text.trim_end().to_string()
}

/// Whether a row that said `then` is the one that says `now`. A resize wraps it earlier or joins
/// it with the next one, so either can be the start of the other.
fn same_row(then: &str, now: &str) -> bool {
    !now.is_empty() && !then.is_empty() && (then.starts_with(now) || now.starts_with(then))
}

/// The first row in `top..below` with text on it (a prompt theme may start with an empty line),
/// or `top`.
fn first_row_with_text(term: &Terminal, top: u64, below: u64) -> u64 {
    const MAX_PROMPT_ROWS: u64 = 8;
    (top..below.min(top + MAX_PROMPT_ROWS))
        .find(|&row| !row_text(term, row).is_empty())
        .unwrap_or(top)
}

/// What [`PaneCommands::visible`] found.
pub(crate) struct VisibleTimes {
    times: Vec<WireCommandTime>,
    version: u64,
}

/// The command times a client holds for a pane.
#[derive(Clone, Default)]
pub(crate) struct SentTimes {
    times: Vec<WireCommandTime>,
    version: u64,
}

impl SentTimes {
    /// The value for `WireFrameUpdate::command_times` that brings the client to `now`.
    pub(crate) fn update(
        &mut self,
        now: VisibleTimes,
        force_full: bool,
    ) -> Option<Vec<WireCommandTime>> {
        self.version = now.version;
        let changed = self.times != now.times;
        if changed {
            self.times = now.times;
        }
        (changed || force_full).then(|| self.times.clone())
    }

    /// Whether a command started, ended or was forgotten since.
    pub(crate) fn outdated(&self, commands: &PaneCommands) -> bool {
        self.version != commands.version
    }

    pub(crate) fn times(&self) -> &[WireCommandTime] {
        &self.times
    }
}
