//! The panes this window has focused, in every tab and session, by how recently.

use iskra_proto::{PaneId, SessionId};

#[derive(Debug, Default)]
pub struct FocusHistory {
    /// Each pane once, with its session id and latest known session name, most recent last.
    panes: Vec<(PaneId, SessionId, String)>,
}

impl FocusHistory {
    pub fn record(&mut self, pane: PaneId, session_id: SessionId, session: &str) {
        self.rename_session(session_id, session);
        if self.panes.last().is_some_and(|(p, _, _)| *p == pane) {
            return;
        }
        self.forget(pane);
        self.panes.push((pane, session_id, session.to_string()));
    }

    /// Update stored session names whenever a session is renamed so `last_pane` keeps working.
    pub fn rename_session(&mut self, session_id: SessionId, session: &str) {
        for (_, sid, name) in &mut self.panes {
            if *sid == session_id && name != session {
                name.clear();
                name.push_str(session);
            }
        }
    }

    /// Drop a pane that exited.
    pub fn forget(&mut self, pane: PaneId) {
        self.panes.retain(|(p, _, _)| *p != pane);
    }

    /// The pane focused most recently other than `current`, and its session's name.
    pub fn last_before(&self, current: Option<PaneId>) -> Option<(PaneId, &str)> {
        self.panes
            .iter()
            .rev()
            .find(|(p, _, _)| Some(*p) != current)
            .map(|(p, _, session)| (*p, session.as_str()))
    }

    /// Orders panes by focus: higher is more recent, `None` (the lowest) is never focused.
    pub fn rank(&self, pane: PaneId) -> Option<usize> {
        self.panes.iter().position(|(p, _, _)| *p == pane)
    }
}
