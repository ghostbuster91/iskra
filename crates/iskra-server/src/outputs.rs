//! The list of a pane's past command outputs a client picks from.
//!
//! Between the listing and the pick the pane keeps printing, and once scrollback is full every row
//! moves up. One tracked row tells how far: rows above it move together with it.

use iskra_proto::{PaneId, WireCommandOutput, WireReply};
use iskra_vt::{ExtractMode, MarkId, Terminal};

/// Commands a listing goes back.
const MAX_LISTED: usize = 200;

/// The pane's latest listing.
pub struct ListedOutputs {
    /// Tracks the newest listed prompt; also names the listing.
    anchor: MarkId,
    anchor_row: u64,
    /// Another width rewraps the rows, so they no longer move together.
    cols: u16,
    /// Prompt row and command of each entry.
    entries: Vec<(u64, String)>,
}

/// List `term`'s command outputs into `slot`, in place of the listing it held.
pub fn list(
    pane: PaneId,
    term: &mut Terminal,
    cols: u16,
    slot: &mut Option<ListedOutputs>,
) -> WireReply {
    if let Some(old) = slot.take() {
        term.release_mark(old.anchor);
    }
    let found = term.command_outputs(MAX_LISTED);
    let Some(anchor_row) = found.first().map(|o| o.prompt_row) else {
        return WireReply::CommandOutputs {
            pane,
            list: 0,
            outputs: Vec::new(),
        };
    };
    let Some(anchor) = term.mark_screen_row(anchor_row) else {
        return WireReply::Error {
            message: "the pane tracks too many rows".to_string(),
        };
    };
    let (entries, outputs) = found
        .into_iter()
        .map(|o| {
            let rows = u32::try_from(o.end_row - o.start_row + 1).unwrap_or(u32::MAX);
            let entry = (o.prompt_row, o.command.clone());
            let wire = WireCommandOutput {
                command: o.command,
                last_line: o.last_line,
                rows,
            };
            (entry, wire)
        })
        .unzip();
    *slot = Some(ListedOutputs {
        anchor,
        anchor_row,
        cols,
        entries,
    });
    WireReply::CommandOutputs {
        pane,
        list: anchor.raw(),
        outputs,
    }
}

/// The output of entry `index` of the listing `list`, wherever its rows are now.
pub fn extract(
    pane: PaneId,
    term: &Terminal,
    cols: u16,
    listed: Option<&ListedOutputs>,
    list: u64,
    index: u32,
) -> WireReply {
    let text = listed
        .filter(|l| l.anchor.raw() == list && l.cols == cols)
        .and_then(|l| {
            let (row, command) = l.entries.get(usize::try_from(index).ok()?)?;
            let below_anchor = l.anchor_row.checked_sub(*row)?;
            let row = term.mark_row(l.anchor)?.checked_sub(below_anchor)?;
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
    use super::*;

    fn run(term: &mut Terminal, command: &str, output: &str) {
        term.vt_write(
            format!(
                "\x1b]133;A\x07$ \x1b]133;B\x07{command}\r\n\x1b]133;C\x07{output}\r\n\x1b]133;D;0\x07"
            )
            .as_bytes(),
        );
    }

    fn listing(reply: WireReply) -> (u64, Vec<String>) {
        match reply {
            WireReply::CommandOutputs { list, outputs, .. } => {
                (list, outputs.into_iter().map(|o| o.command).collect())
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
        let (list_id, commands) = listing(list(pane, &mut term, COLS, &mut slot));
        assert_eq!(commands.len(), MAX_LISTED);
        let pick = |term: &Terminal, slot: &Option<ListedOutputs>, id, index| match extract(
            pane,
            term,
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
        let row_before = term.mark_row(slot.as_ref().expect("listed").anchor);
        let mut moved = false;
        for n in 4000..9000 {
            run(&mut term, "make", &format!("build {n}"));
            let row = term.mark_row(slot.as_ref().expect("listed").anchor);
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
        let (next, _) = listing(list(pane, &mut term, COLS, &mut slot));
        assert_eq!(pick(&term, &slot, list_id, 0), None);
        assert_eq!(
            pick(&term, &slot, next, 0).as_deref(),
            Some("the newest build")
        );
        assert_eq!(term.mark_count(), 1);
    }
}
