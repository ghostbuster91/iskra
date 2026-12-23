//! Time marks (ADR-0035): what the label at the right edge of a command's first row says, and
//! where it fits. The server sends when each command ran; whether to show it is up to the window.

use std::time::Duration;

use iskra_proto::{WireCommandOutcome, WireCommandTime};
use iskra_vt::{CellWidth, Frame};

use crate::app::duration_label;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeMark {
    pub row: u16,
    /// Where the label starts; it ends at the pane's last column.
    pub col: u16,
    pub text: String,
    /// The command ended with an exit code other than 0.
    pub failed: bool,
}

/// Columns kept free between a row's text and its label.
const GAP: u16 = 1;

/// The labels for `times`, on a pane showing `cols` columns of `frame`. Text is never covered: a
/// label that does not fit beside it is cut to the time alone, or left out. So is one on an empty
/// row, whose command was wiped off the screen.
pub fn time_marks(
    times: &[WireCommandTime],
    frame: &Frame,
    cols: u16,
    now_ms: u64,
) -> Vec<TimeMark> {
    let cols = cols.min(frame.cols);
    let today = LocalTime::at(now_ms);
    times
        .iter()
        .filter_map(|time| {
            let used = used_cols(frame, time.row, cols);
            if used == 0 {
                return None;
            }
            let clock = LocalTime::at(time.started_ms).label(&today);
            let (outcome, failed) = outcome_label(time.outcome);
            let full = format!("{clock}{outcome}");
            [full, clock].into_iter().find_map(|text| {
                let width = u16::try_from(text.chars().count()).ok()?;
                let col = cols.checked_sub(width)?;
                (col >= used + GAP).then_some(TimeMark {
                    row: time.row,
                    col,
                    text,
                    failed,
                })
            })
        })
        .collect()
}

/// Columns of `row` up to and including the last one with something in it.
fn used_cols(frame: &Frame, row: u16, cols: u16) -> u16 {
    (0..cols)
        .rev()
        .find(|&col| {
            frame.cell(row, col).is_some_and(|c| {
                c.width() == CellWidth::SpacerTail || !c.text.as_str().trim().is_empty()
            })
        })
        .map_or(0, |col| col + 1)
}

fn outcome_label(outcome: WireCommandOutcome) -> (String, bool) {
    match outcome {
        WireCommandOutcome::Running => (" · running".to_string(), false),
        WireCommandOutcome::Unknown => (String::new(), false),
        WireCommandOutcome::Finished {
            duration_ms,
            exit_code,
        } => {
            let took = took_label(duration_ms);
            match exit_code {
                Some(code) if code != 0 => (format!(" · {took} · exit {code}"), true),
                _ => (format!(" · {took}"), false),
            }
        }
    }
}

/// How long a command ran: as notifications say it, but to a tenth for a few seconds.
fn took_label(ms: u64) -> String {
    match ms {
        0 => "<1ms".to_string(),
        1000..10_000 => format!("{}.{}s", ms / 1000, ms % 1000 / 100),
        _ => duration_label(Duration::from_millis(ms)),
    }
}

/// A moment on this machine's clock, in its time zone.
struct LocalTime(libc::tm);

impl LocalTime {
    fn at(unix_ms: u64) -> Self {
        let secs = libc::time_t::try_from(unix_ms / 1000).unwrap_or(0);
        // SAFETY: both pointers are valid for the call, and a zeroed `tm` is a valid one, which
        // is what is left if the time can't be represented.
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&secs, &mut tm);
            tm
        };
        Self(tm)
    }

    /// `19:59:16`, with the date in front for another day than `today`.
    fn label(&self, today: &Self) -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let tm = &self.0;
        let clock = format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
        if (tm.tm_year, tm.tm_yday) == (today.0.tm_year, today.0.tm_yday) {
            return clock;
        }
        let month = usize::try_from(tm.tm_mon)
            .ok()
            .and_then(|m| MONTHS.get(m))
            .unwrap_or(&"?");
        format!("{month} {} {clock}", tm.tm_mday)
    }
}

#[cfg(test)]
mod tests {
    use iskra_vt::{Rgb, Terminal};

    use super::*;

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    const NOW: u64 = 1_798_052_357_000;

    fn frame(cols: u16, rows: &[&str]) -> Frame {
        let mut term = Terminal::new(cols, rows.len() as u16, 10, 20).expect("terminal");
        term.vt_write(rows.join("\r\n").as_bytes());
        let mut frame = Frame::blank(
            cols,
            rows.len() as u16,
            Rgb::new(0, 0, 0),
            Rgb::new(0, 0, 0),
        );
        let dirty = term.snapshot_dirty(true).expect("rows");
        frame.apply_dirty_rows(dirty);
        frame
    }

    fn finished(row: u16, exit_code: i32) -> WireCommandTime {
        WireCommandTime {
            row,
            started_ms: NOW,
            outcome: WireCommandOutcome::Finished {
                duration_ms: 2300,
                exit_code: Some(exit_code),
            },
        }
    }

    #[test]
    fn labels_say_when_how_long_and_how_it_failed() {
        let frame = frame(40, &["$ a", "$ b", "$ c", "$ d"]);
        let times = [
            finished(0, 0),
            finished(1, 3),
            WireCommandTime {
                row: 2,
                started_ms: NOW,
                outcome: WireCommandOutcome::Running,
            },
            WireCommandTime {
                row: 3,
                started_ms: NOW - 3 * DAY_MS,
                outcome: WireCommandOutcome::Unknown,
            },
        ];
        let marks = time_marks(&times, &frame, 40, NOW);
        // The clock depends on the time zone of the machine; the rest does not.
        let clock = &marks[0].text[..8];
        assert_eq!(marks[0].text, format!("{clock} · 2.3s"));
        assert_eq!(marks[1].text, format!("{clock} · 2.3s · exit 3"));
        assert_eq!(marks[2].text, format!("{clock} · running"));
        assert!(marks[3].text.len() > 8 && marks[3].text.ends_with(&clock[2..]));
        assert_eq!(
            marks.iter().map(|m| m.failed).collect::<Vec<_>>(),
            [false, true, false, false]
        );
        for mark in &marks {
            assert_eq!(usize::from(mark.col) + mark.text.chars().count(), 40);
        }
    }

    #[test]
    fn labels_never_cover_text() {
        // 8 columns for the time, 15 with " · 2.3s", and one free before either.
        let frame = frame(20, &["1234", "12345", "12345678901", "123456789012", ""]);
        let times = [0, 1, 2, 3, 4].map(|row| finished(row, 0));
        let marks: Vec<_> = time_marks(&times, &frame, 20, NOW)
            .into_iter()
            .map(|m| (m.row, m.col))
            .collect();
        assert_eq!(marks, [(0, 5), (1, 12), (2, 12)]);
    }
}
