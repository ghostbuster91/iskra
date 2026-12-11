//! The panes this window has focused, in every tab and session, by how recently.

use iskra_proto::PaneId;

#[derive(Debug, Default)]
pub struct FocusHistory {
    /// Each pane once, with its session's name, the most recently focused last.
    panes: Vec<(PaneId, String)>,
}

impl FocusHistory {
    pub fn record(&mut self, pane: PaneId, session: &str) {
        if self.panes.last().is_some_and(|(p, _)| *p == pane) {
            return;
        }
        self.forget(pane);
        self.panes.push((pane, session.to_string()));
    }

    /// Drop a pane that exited.
    pub fn forget(&mut self, pane: PaneId) {
        self.panes.retain(|(p, _)| *p != pane);
    }

    /// The pane focused most recently other than `current`, and its session's name.
    pub fn last_before(&self, current: Option<PaneId>) -> Option<(PaneId, &str)> {
        self.panes
            .iter()
            .rev()
            .find(|(p, _)| Some(*p) != current)
            .map(|(p, session)| (*p, session.as_str()))
    }

    /// Orders panes by focus: higher is more recent, `None` (the lowest) is never focused.
    pub fn rank(&self, pane: PaneId) -> Option<usize> {
        self.panes.iter().position(|(p, _)| *p == pane)
    }
}
