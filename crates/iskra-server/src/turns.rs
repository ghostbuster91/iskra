//! Per-pane agent turns (Agent Turn Protocol, `OSC 7502`, and its `iskra set-turn` side channel).
//!
//! A pane gets a [`PaneTurns`] on its first turn message. It holds the turn being reassembled
//! (only while one is open) and a short history of completed turns. Each turn may own two tracked
//! row marks in the pane's `Terminal`: where it began (a jump stop, like an OSC 133 prompt) and
//! where it ended. Marks that are no longer needed are pushed to a `released` list for the caller
//! to free with `Terminal::release_mark`.

use std::collections::VecDeque;

use iskra_proto::WireTurnMeta;
use iskra_vt::MarkId;
use iskra_vt::osc7502::MAX_TURN_BYTES;

/// Completed turns kept per pane.
pub const MAX_HISTORY_TURNS: usize = 32;
/// Reply bytes kept per pane across the history (the newest turn is always kept).
pub const MAX_HISTORY_BYTES: usize = 4 * MAX_TURN_BYTES;

/// Id used for turns reported over IPC, which carry no id of their own.
const IPC_TURN_ID: &str = "\0ipc";

#[derive(Debug)]
struct OpenTurn {
    id: String,
    app: Option<String>,
    prompt: Option<String>,
    next_seq: u64,
    buf: Vec<u8>,
    /// Total decoded bytes received across all chunks (continues counting past `MAX_TURN_BYTES`).
    total_bytes: u64,
    truncated: bool,
    /// A `seq` gap or repeat: the turn is dropped at `end`.
    broken: bool,
    begin: Option<MarkId>,
}

#[derive(Debug)]
pub struct DoneTurn {
    /// Never reused within the pane, so a turn can be named after the history moved on.
    pub id: u64,
    pub meta: WireTurnMeta,
    pub text: Box<str>,
    pub begin: Option<MarkId>,
    pub end: Option<MarkId>,
}

/// What [`PaneTurns::turn_at`] found at a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnAt {
    /// A completed turn (index into the history) starting at this row.
    Done(usize, u64),
    /// The open turn, starting at this row.
    Open(u64),
}

#[derive(Debug, Default)]
pub struct PaneTurns {
    open: Option<OpenTurn>,
    done: VecDeque<DoneTurn>,
    done_bytes: usize,
    next_id: u64,
}

/// Cut `text` to at most `max` bytes on a char boundary.
fn truncate_str(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    true
}

impl PaneTurns {
    fn drop_open(&mut self, released: &mut Vec<MarkId>) {
        if let Some(open) = self.open.take() {
            released.extend(open.begin);
        }
    }

    /// A turn starts. Any unfinished turn is discarded.
    pub fn begin(
        &mut self,
        id: String,
        app: Option<String>,
        prompt: Option<String>,
        mark: Option<MarkId>,
        released: &mut Vec<MarkId>,
    ) {
        self.drop_open(released);
        self.open = Some(OpenTurn {
            id,
            app,
            prompt,
            next_seq: 0,
            buf: Vec::new(),
            total_bytes: 0,
            truncated: false,
            broken: false,
            begin: mark,
        });
    }

    /// One chunk of the open turn's reply. Chunks for another id are ignored.
    pub fn data(&mut self, id: &str, seq: u64, data: &[u8]) {
        let Some(open) = self.open.as_mut().filter(|o| o.id == id && !o.broken) else {
            return;
        };
        if seq != open.next_seq {
            open.broken = true;
            open.buf = Vec::new();
            return;
        }
        open.next_seq += 1;
        open.total_bytes = open.total_bytes.saturating_add(data.len() as u64);
        let room = MAX_TURN_BYTES.saturating_sub(open.buf.len());
        if data.len() > room {
            open.truncated = true;
        }
        open.buf.extend_from_slice(&data[..data.len().min(room)]);
    }

    /// Complete the open turn `id`. Returns the committed turn, or `None` (and releases
    /// `end_mark`) when there is no matching valid turn: unknown id, `seq` gap, a byte count that
    /// doesn't match `n`, or invalid UTF-8.
    pub fn end(
        &mut self,
        id: &str,
        n: Option<u64>,
        end_mark: Option<MarkId>,
        now_ms: u64,
        released: &mut Vec<MarkId>,
    ) -> Option<&DoneTurn> {
        if self.open.as_ref().is_none_or(|o| o.id != id) {
            released.extend(end_mark);
            return None;
        }
        let open = self.open.take()?;
        let fail = |released: &mut Vec<MarkId>| {
            released.extend(open.begin);
            released.extend(end_mark);
        };
        if open.broken || n.is_some_and(|n| n != open.total_bytes) {
            fail(released);
            return None;
        }
        let text = match String::from_utf8(open.buf) {
            Ok(t) => t,
            // A cut at the cap may split the last character; keep the valid prefix.
            Err(e) if open.truncated && e.utf8_error().error_len().is_none() => {
                let valid = e.utf8_error().valid_up_to();
                let mut bytes = e.into_bytes();
                bytes.truncate(valid);
                String::from_utf8(bytes).ok()?
            }
            Err(_) => {
                fail(released);
                return None;
            }
        };
        self.commit(
            text,
            open.truncated,
            open.app,
            open.prompt,
            open.begin,
            end_mark,
            now_ms,
            released,
        )
    }

    /// Discard the open turn `id`.
    pub fn abort(&mut self, id: &str, released: &mut Vec<MarkId>) {
        if self.open.as_ref().is_some_and(|o| o.id == id) {
            self.drop_open(released);
        }
    }

    /// Discard any open turn (e.g. on terminal reset `RIS`).
    pub fn abort_open(&mut self, released: &mut Vec<MarkId>) {
        self.drop_open(released);
    }

    /// IPC `begin` (no id, no data chunks).
    pub fn begin_ipc(
        &mut self,
        app: Option<String>,
        prompt: Option<String>,
        mark: Option<MarkId>,
        released: &mut Vec<MarkId>,
    ) {
        self.begin(IPC_TURN_ID.to_string(), app, prompt, mark, released);
    }

    /// IPC `end` with the whole reply. Completes the open IPC turn, or records a turn without a
    /// start mark if none is open (e.g. the hook was installed mid-turn).
    #[allow(clippy::too_many_arguments)]
    pub fn end_ipc(
        &mut self,
        app: Option<String>,
        mut text: String,
        end_mark: Option<MarkId>,
        now_ms: u64,
        released: &mut Vec<MarkId>,
    ) -> Option<&DoneTurn> {
        let (begin, prompt, open_app) = match self.open.take() {
            Some(o) if o.id == IPC_TURN_ID => (o.begin, o.prompt, o.app),
            other => {
                released.extend(other.and_then(|o| o.begin));
                (None, None, None)
            }
        };
        let truncated = truncate_str(&mut text, MAX_TURN_BYTES);
        self.commit(
            text,
            truncated,
            app.or(open_app),
            prompt,
            begin,
            end_mark,
            now_ms,
            released,
        )
    }

    /// IPC `abort`.
    pub fn abort_ipc(&mut self, released: &mut Vec<MarkId>) {
        self.abort(IPC_TURN_ID, released);
    }

    #[allow(clippy::too_many_arguments)]
    fn commit(
        &mut self,
        text: String,
        truncated: bool,
        app: Option<String>,
        prompt: Option<String>,
        begin: Option<MarkId>,
        end: Option<MarkId>,
        now_ms: u64,
        released: &mut Vec<MarkId>,
    ) -> Option<&DoneTurn> {
        let lines = if text.is_empty() {
            0
        } else {
            text.lines().count().max(1)
        };
        let meta = WireTurnMeta {
            app,
            prompt,
            bytes: text.len() as u64,
            lines: u32::try_from(lines).unwrap_or(u32::MAX),
            truncated,
            finished_at_ms: now_ms,
        };
        self.done_bytes += text.len();
        let id = self.next_id;
        self.next_id += 1;
        self.done.push_back(DoneTurn {
            id,
            meta,
            text: text.into_boxed_str(),
            begin,
            end,
        });
        while self.done.len() > 1
            && (self.done.len() > MAX_HISTORY_TURNS || self.done_bytes > MAX_HISTORY_BYTES)
        {
            if let Some(old) = self.done.pop_front() {
                self.done_bytes -= old.text.len();
                released.extend(old.begin);
                released.extend(old.end);
            }
        }
        // The loop above always keeps the turn just pushed.
        self.done.back()
    }

    pub fn last_done(&self) -> Option<&DoneTurn> {
        self.done.back()
    }

    pub fn done(&self, index: usize) -> Option<&DoneTurn> {
        self.done.get(index)
    }

    /// The completed turns, newest first.
    pub fn done_newest_first(&self) -> impl Iterator<Item = &DoneTurn> {
        self.done.iter().rev()
    }

    pub fn done_by_id(&self, id: u64) -> Option<&DoneTurn> {
        self.done.iter().find(|t| t.id == id)
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_none() && self.done.is_empty()
    }

    /// Where a completed turn starts. One without a start mark (the agent went on by itself after
    /// it had stopped) starts where the turn before it ended.
    pub fn start_row(
        &self,
        turn: &DoneTurn,
        row_of: impl Fn(MarkId) -> Option<u64>,
    ) -> Option<u64> {
        let mark = turn.begin.or_else(|| {
            let index = self.done.iter().position(|t| t.id == turn.id)?;
            self.done.get(index.checked_sub(1)?)?.end
        });
        row_of(mark?)
    }

    /// Start rows of every turn that has one, sorted and deduplicated.
    pub fn anchor_rows(&self, row_of: impl Fn(MarkId) -> Option<u64>) -> Vec<u64> {
        let mut rows: Vec<u64> = self
            .done
            .iter()
            .filter_map(|t| self.start_row(t, &row_of))
            .chain(self.open.as_ref().and_then(|o| row_of(o.begin?)))
            .collect();
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    /// The turn with the nearest start row at or above `row`.
    pub fn turn_at(&self, row: u64, row_of: impl Fn(MarkId) -> Option<u64>) -> Option<TurnAt> {
        let mut best: Option<TurnAt> = None;
        let start = |t: &TurnAt| match *t {
            TurnAt::Done(_, r) | TurnAt::Open(r) => r,
        };
        let candidates = self
            .done
            .iter()
            .enumerate()
            .filter_map(|(i, t)| Some(TurnAt::Done(i, self.start_row(t, &row_of)?)))
            .chain(
                self.open
                    .as_ref()
                    .and_then(|o| Some(TurnAt::Open(row_of(o.begin?)?))),
            );
        for c in candidates {
            // Later turns win ties: a turn reported without output keeps its start mark too.
            if start(&c) <= row && best.as_ref().is_none_or(|b| start(&c) >= start(b)) {
                best = Some(c);
            }
        }
        best
    }

    /// History index of the newest completed turn.
    pub fn last_done_index(&self) -> Option<usize> {
        self.done.len().checked_sub(1)
    }

    /// Release every mark (pane closing).
    pub fn release_all(&mut self, released: &mut Vec<MarkId>) {
        self.drop_open(released);
        for t in self.done.drain(..) {
            released.extend(t.begin);
            released.extend(t.end);
        }
        self.done_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(n: u64) -> Option<MarkId> {
        Some(MarkId::for_tests(n))
    }

    #[test]
    fn reassembles_chunks_and_keeps_history() {
        let mut t = PaneTurns::default();
        let mut rel = Vec::new();
        t.begin(
            "1".into(),
            Some("codex".into()),
            Some("hi".into()),
            m(1),
            &mut rel,
        );
        t.data("1", 0, "héllo ".as_bytes());
        t.data("2", 0, b"other turn"); // wrong id: ignored
        t.data("1", 1, b"world\nbye");
        let done = t.end("1", Some(16), m(2), 5, &mut rel).expect("commit");
        assert_eq!(&*done.text, "héllo world\nbye");
        assert_eq!(done.meta.lines, 2);
        assert_eq!(done.meta.bytes, 16);
        assert_eq!(done.meta.app.as_deref(), Some("codex"));
        assert!(rel.is_empty());

        // A new begin discards an unfinished turn and releases its mark.
        t.begin("2".into(), None, None, m(3), &mut rel);
        t.begin("3".into(), None, None, m(4), &mut rel);
        assert_eq!(rel, vec![MarkId::for_tests(3)]);
        t.abort("3", &mut rel);
        assert_eq!(rel.len(), 2);
        assert_eq!(&*t.last_done().unwrap().text, "héllo world\nbye");
    }

    #[test]
    fn rejects_seq_gaps_bad_counts_and_invalid_utf8() {
        let mut t = PaneTurns::default();
        let mut rel = Vec::new();
        t.begin("1".into(), None, None, m(1), &mut rel);
        t.data("1", 1, b"skipped zero");
        assert!(t.end("1", None, m(2), 0, &mut rel).is_none());
        assert_eq!(rel.len(), 2);

        t.begin("2".into(), None, None, None, &mut rel);
        t.data("2", 0, b"abc");
        assert!(t.end("2", Some(4), None, 0, &mut rel).is_none());

        t.begin("3".into(), None, None, None, &mut rel);
        t.data("3", 0, &[0xff, 0xfe]);
        assert!(t.end("3", None, None, 0, &mut rel).is_none());

        // `end` for an id that is not open releases the end mark.
        rel.clear();
        assert!(t.end("9", None, m(7), 0, &mut rel).is_none());
        assert_eq!(rel, vec![MarkId::for_tests(7)]);
        assert!(t.last_done().is_none());
    }

    #[test]
    fn truncates_at_the_cap_on_a_char_boundary() {
        let mut t = PaneTurns::default();
        let mut rel = Vec::new();
        t.begin("1".into(), None, None, None, &mut rel);
        let mut big = vec![b'a'; MAX_TURN_BYTES - 1];
        big.extend_from_slice("é tail".as_bytes()); // 'é' straddles the cap
        t.data("1", 0, &big);
        let done = t
            .end("1", Some(big.len() as u64), None, 0, &mut rel)
            .unwrap();
        assert!(done.meta.truncated);
        assert_eq!(done.text.len(), MAX_TURN_BYTES - 1);

        // `n` mismatch still drops a truncated turn.
        t.begin("2".into(), None, None, m(9), &mut rel);
        t.data("2", 0, &big);
        assert!(
            t.end("2", Some(big.len() as u64 + 1), m(10), 0, &mut rel)
                .is_none()
        );
        assert_eq!(rel, vec![MarkId::for_tests(9), MarkId::for_tests(10)]);

        // `abort_open` discards an unfinished turn without affecting completed history.
        rel.clear();
        t.begin("3".into(), None, None, m(11), &mut rel);
        t.data("3", 0, b"partial");
        t.abort_open(&mut rel);
        assert_eq!(rel, vec![MarkId::for_tests(11)]);
        assert!(t.end("3", None, None, 0, &mut rel).is_none());
        assert_eq!(t.last_done().unwrap().text.len(), MAX_TURN_BYTES - 1);

        let ipc = t
            .end_ipc(None, "x".repeat(MAX_TURN_BYTES + 3), None, 0, &mut rel)
            .unwrap();
        assert!(ipc.meta.truncated);
        assert_eq!(ipc.text.len(), MAX_TURN_BYTES);
    }

    #[test]
    fn ipc_turns_and_history_eviction_release_marks() {
        let mut t = PaneTurns::default();
        let mut rel = Vec::new();
        t.begin_ipc(
            Some("claude-code".into()),
            Some("do it".into()),
            m(1),
            &mut rel,
        );
        let d = t.end_ipc(None, "done".into(), m(2), 1, &mut rel).unwrap();
        assert_eq!(d.meta.app.as_deref(), Some("claude-code"));
        assert_eq!(d.meta.prompt.as_deref(), Some("do it"));
        assert_eq!((d.begin, d.end), (m(1), m(2)));

        // End without a begin: no start mark.
        let d = t.end_ipc(None, "again".into(), None, 2, &mut rel).unwrap();
        assert_eq!(d.begin, None);

        for i in 0..MAX_HISTORY_TURNS as u64 {
            t.begin_ipc(None, None, m(100 + i), &mut rel);
            t.end_ipc(None, format!("turn {i}"), None, 3, &mut rel);
        }
        assert_eq!(t.done.len(), MAX_HISTORY_TURNS);
        // The first turn (marks 1 and 2) was evicted.
        assert!(rel.contains(&MarkId::for_tests(1)) && rel.contains(&MarkId::for_tests(2)));
    }

    #[test]
    fn finds_turns_by_row() {
        let mut t = PaneTurns::default();
        let mut rel = Vec::new();
        let rows = |id: MarkId| Some(id.raw() * 10);
        t.begin_ipc(None, None, m(1), &mut rel); // row 10
        t.end_ipc(None, "a".into(), None, 0, &mut rel);
        t.begin_ipc(None, None, m(3), &mut rel); // row 30
        t.end_ipc(None, "b".into(), None, 0, &mut rel);
        t.begin_ipc(None, None, m(5), &mut rel); // row 50, still open
        assert_eq!(t.turn_at(5, rows), None);
        assert_eq!(t.turn_at(10, rows), Some(TurnAt::Done(0, 10)));
        assert_eq!(t.turn_at(49, rows), Some(TurnAt::Done(1, 30)));
        assert_eq!(t.turn_at(99, rows), Some(TurnAt::Open(50)));
        assert_eq!(t.anchor_rows(rows), vec![10, 30, 50]);

        // The agent stopped, went on by itself and stopped again.
        t.end_ipc(None, "c".into(), m(6), 0, &mut rel);
        t.end_ipc(None, "d".into(), m(8), 0, &mut rel);
        assert_eq!(t.turn_at(59, rows), Some(TurnAt::Done(2, 50)));
        assert_eq!(t.turn_at(75, rows), Some(TurnAt::Done(3, 60)));
        assert_eq!(t.anchor_rows(rows), vec![10, 30, 50, 60]);

        t.release_all(&mut rel);
        assert!(t.is_empty());
    }
}
