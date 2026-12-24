//! The list of a pane's past command outputs and agent replies a client picks from.
//!
//! Between the listing and the pick the pane keeps printing, and once scrollback is full every row
//! moves up. One tracked row tells how far: rows above it move together with it. A reply is kept
//! as text by [`PaneTurns`], so it is found by its turn's id wherever the rows went.

use iskra_proto::{PaneId, WirePastOutput, WireReply};
use iskra_vt::{CommandOutput, ExtractMode, MarkId, Terminal};

use crate::turns::{DoneTurn, PaneTurns};

/// Commands a listing goes back.
const MAX_LISTED: usize = 200;
/// Characters of a reply's first line sent with a listing.
const MAX_FIRST_LINE: usize = 200;

/// One client's latest listing of a pane.
pub struct ListedOutputs {
    /// Names the listing; never reused within the slot.
    id: u64,
    /// Tracks the newest listed prompt, and the row it was on. `None` without commands.
    anchor: Option<(MarkId, u64)>,
    /// Another width rewraps the rows, so they no longer move together.
    cols: u16,
    entries: Vec<Entry>,
}

impl ListedOutputs {
    /// Release the anchor mark held by this listing while its terminal still lives.
    pub fn release(&mut self, term: &mut Terminal) {
        if let Some((mark, _)) = self.anchor.take() {
            term.release_mark(mark);
        }
    }
}

enum Entry {
    Command {
        prompt_row: u64,
        command: String,
    },
    /// The id of a completed turn.
    Reply(u64),
}

/// List `term`'s command outputs and the replies in `turns` into `slot`, newest first, in place of
/// the listing it held.
pub fn list(
    pane: PaneId,
    term: &mut Terminal,
    turns: Option<&PaneTurns>,
    cols: u16,
    slot: &mut Option<ListedOutputs>,
) -> WireReply {
    let old = slot.take();
    let id = old.as_ref().map_or(1, |l| l.id + 1);
    if let Some((mark, _)) = old.and_then(|l| l.anchor) {
        term.release_mark(mark);
    }
    let commands = term.command_outputs(MAX_LISTED);
    let newest_row = commands.first().map(|o| o.prompt_row);
    let anchor = newest_row.and_then(|row| Some((term.mark_screen_row(row)?, row)));
    let untracked = newest_row.is_some() && anchor.is_none();
    let (entries, outputs): (Vec<Entry>, Vec<WirePastOutput>) = if untracked {
        // Replies are stored as text and don't need the command anchor mark: return them even when
        // the terminal's mark table is full, and error only when nothing could be listed.
        merge(Vec::new(), replies_with_rows(term, turns)).unzip()
    } else {
        merge(commands, replies_with_rows(term, turns)).unzip()
    };
    let failed = untracked && outputs.is_empty();
    *slot = Some(ListedOutputs {
        id,
        anchor,
        cols,
        entries,
    });
    if failed {
        return WireReply::Error {
            message: "the pane tracks too many rows".to_string(),
        };
    }
    WireReply::CommandOutputs {
        pane,
        list: id,
        outputs,
    }
}

/// The turns that replied something, newest first, each with a row to order it among the commands.
/// A turn whose rows are gone sits with the turn after it; with none after it, it counts as the
/// newest.
fn replies_with_rows<'a>(
    term: &'a Terminal,
    turns: Option<&'a PaneTurns>,
) -> impl Iterator<Item = (u64, &'a DoneTurn)> {
    turns
        .into_iter()
        .flat_map(PaneTurns::done_newest_first)
        .scan(u64::MAX, |row, turn| {
            let known = [turn.begin, turn.end]
                .into_iter()
                .flatten()
                .find_map(|mark| term.mark_row(mark));
            *row = known.map_or(*row, |known| known.min(*row));
            Some((*row, turn))
        })
        .filter(|(_, turn)| !turn.text.trim().is_empty())
}

/// Both lists, each newest first, as one.
fn merge<'a>(
    commands: Vec<CommandOutput>,
    replies: impl Iterator<Item = (u64, &'a DoneTurn)>,
) -> impl Iterator<Item = (Entry, WirePastOutput)> {
    let mut commands = commands.into_iter().peekable();
    let mut replies = replies.peekable();
    std::iter::from_fn(move || {
        let newest_command = commands.peek().map(|c| c.prompt_row);
        // A turn marked on a prompt's own row came after that prompt.
        match replies.next_if(|(row, _)| newest_command.is_none_or(|c| *row >= c)) {
            Some((_, turn)) => Some(reply_entry(turn)),
            None => commands.next().map(command_entry),
        }
    })
}

fn command_entry(o: CommandOutput) -> (Entry, WirePastOutput) {
    let entry = Entry::Command {
        prompt_row: o.prompt_row,
        command: o.command.clone(),
    };
    let wire = WirePastOutput::Command {
        command: o.command,
        last_line: o.last_line,
        rows: u32::try_from(o.end_row - o.start_row + 1).unwrap_or(u32::MAX),
    };
    (entry, wire)
}

fn reply_entry(turn: &DoneTurn) -> (Entry, WirePastOutput) {
    let first_line = turn
        .text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let wire = WirePastOutput::AgentReply {
        app: turn.meta.app.clone(),
        prompt: turn.meta.prompt.clone(),
        first_line: first_line.chars().take(MAX_FIRST_LINE).collect(),
        lines: turn.meta.lines,
    };
    (Entry::Reply(turn.id), wire)
}

/// The text of entry `index` of the listing `list`, wherever its rows are now.
pub fn extract(
    pane: PaneId,
    term: &Terminal,
    turns: Option<&PaneTurns>,
    cols: u16,
    listed: Option<&ListedOutputs>,
    list: u64,
    index: u32,
) -> WireReply {
    let text = listed.filter(|l| l.id == list).and_then(|l| {
        match l.entries.get(usize::try_from(index).ok()?)? {
            Entry::Reply(id) => Some(turns?.done_by_id(*id)?.text.to_string()),
            Entry::Command {
                prompt_row,
                command,
            } => {
                let (mark, anchor_row) = l.anchor.filter(|_| l.cols == cols)?;
                let below_anchor = anchor_row.checked_sub(*prompt_row)?;
                let row = term.mark_row(mark)?.checked_sub(below_anchor)?;
                let output = term.command_output_at_prompt(row)?;
                (output.command == *command).then(|| {
                    term.extract_screen_range(
                        output.start_row,
                        0,
                        output.end_row,
                        u16::MAX,
                        ExtractMode::Line,
                    )
                })
            }
        }
    });
    match text {
        Some(text) => WireReply::ExtractedText { pane, text },
        None => WireReply::Error {
            message: "that output is no longer where it was listed".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use iskra_vt::TerminalEvent;

    use super::*;

    fn run(term: &mut Terminal, command: &str, output: &str) {
        term.vt_write(
            format!(
                "\x1b]133;A\x07$ \x1b]133;B\x07{command}\r\n\x1b]133;C\x07{output}\r\n\x1b]133;D;0\x07"
            )
            .as_bytes(),
        );
        // The server takes the events and with them the marks they hold.
        for event in term.take_events() {
            if let TerminalEvent::PromptStarted { mark: Some(mark) }
            | TerminalEvent::CommandStarted {
                mark: Some(mark), ..
            } = event
            {
                term.release_mark(mark);
            }
        }
    }

    fn label(output: WirePastOutput) -> String {
        match output {
            WirePastOutput::Command { command, .. } => command,
            WirePastOutput::AgentReply { first_line, .. } => first_line,
        }
    }

    fn anchor_row(term: &Terminal, slot: &Option<ListedOutputs>) -> Option<u64> {
        term.mark_row(slot.as_ref()?.anchor?.0)
    }

    fn listing(reply: WireReply) -> (u64, Vec<String>) {
        match reply {
            WireReply::CommandOutputs { list, outputs, .. } => {
                (list, outputs.into_iter().map(label).collect())
            }
            other => panic!("expected a listing, got {other:?}"),
        }
    }

    #[test]
    fn a_listed_output_is_found_after_scrollback_moved_and_never_mistaken_for_another() {
        const COLS: u16 = 40;
        let pane = PaneId(1);
        let mut term = Terminal::new(COLS, 6, 10, 20).expect("terminal init");
        term.set_scrollback_lines(5000);
        let mut slot = None;
        // Scrollback (dropped a page of about 1000 rows at a time) is full of one command.
        for n in 0..4000 {
            run(&mut term, "make", &format!("build {n}"));
        }
        let (list_id, commands) = listing(list(pane, &mut term, None, COLS, &mut slot));
        assert_eq!(commands.len(), MAX_LISTED);
        let pick = |term: &Terminal, slot: &Option<ListedOutputs>, id, index| match extract(
            pane,
            term,
            None,
            COLS,
            slot.as_ref(),
            id,
            index,
        ) {
            WireReply::ExtractedText { text, .. } => Some(text),
            WireReply::Error { .. } => None,
            other => panic!("unexpected reply {other:?}"),
        };
        assert_eq!(
            pick(&term, &slot, list_id, 3).as_deref(),
            Some("build 3996")
        );

        // Rows keep being dropped from the top: the pick is that output or nothing.
        let row_before = anchor_row(&term, &slot);
        let mut moved = false;
        for n in 4000..9000 {
            run(&mut term, "make", &format!("build {n}"));
            let row = anchor_row(&term, &slot);
            match pick(&term, &slot, list_id, 3) {
                Some(text) => {
                    assert_eq!(text, "build 3996");
                    moved |= row != row_before;
                }
                None => break,
            }
        }
        assert!(moved, "the output was picked after its row moved");
        assert_eq!(
            pick(&term, &slot, list_id, 3),
            None,
            "dropped from scrollback"
        );

        // A new listing retires the old one and its mark.
        run(&mut term, "make", "the newest build");
        let (next, _) = listing(list(pane, &mut term, None, COLS, &mut slot));
        assert_eq!(pick(&term, &slot, list_id, 0), None);
        assert_eq!(
            pick(&term, &slot, next, 0).as_deref(),
            Some("the newest build")
        );
        assert_eq!(term.mark_count(), 1);
    }

    #[test]
    fn replies_are_listed_among_commands_and_outlive_their_rows_until_evicted() {
        const COLS: u16 = 40;
        let pane = PaneId(1);
        let mut term = Terminal::new(COLS, 10, 10, 20).expect("terminal init");
        let mut turns = PaneTurns::default();
        let mut released = Vec::new();
        let mut reply = |turns: &mut PaneTurns, mark, text: &str| {
            turns.begin_ipc(None, None, mark, &mut released);
            turns.end_ipc(None, text.to_string(), None, 0, &mut released);
        };
        run(&mut term, "first", "one");
        // Its rows are unknown: it stays with the turn after it.
        reply(&mut turns, None, "\n  reply a\nmore");
        let mark = term.mark_cursor_row();
        term.vt_write(b"agent\r\n");
        reply(&mut turns, mark, "reply b");
        reply(&mut turns, None, " \n");
        run(&mut term, "second", "two");
        let mark = term.mark_cursor_row();
        reply(&mut turns, mark, "reply c");

        let mut slot = None;
        let (id, labels) = listing(list(pane, &mut term, Some(&turns), COLS, &mut slot));
        assert_eq!(labels, ["reply c", "second", "reply b", "reply a", "first"]);

        // Another width loses the commands, not the replies.
        let pick = |turns: &PaneTurns, index| {
            extract(pane, &term, Some(turns), COLS + 1, slot.as_ref(), id, index)
        };
        let text = |text: &str| WireReply::ExtractedText {
            pane,
            text: text.to_string(),
        };
        assert!(matches!(pick(&turns, 1), WireReply::Error { .. }));
        assert_eq!(pick(&turns, 3), text("\n  reply a\nmore"));

        // Newer turns push the oldest out; a kept one is still itself.
        for _ in 0..crate::turns::MAX_HISTORY_TURNS - 1 {
            reply(&mut turns, None, "newer");
        }
        assert!(matches!(pick(&turns, 3), WireReply::Error { .. }));
        assert_eq!(pick(&turns, 0), text("reply c"));
    }
}
