//! The panes this window has focused, in every tab, session and server, by how recently.

use std::collections::HashSet;

use iskra_proto::{PaneId, SessionId};

use crate::servers::ServerId;

#[derive(Debug, Default)]
pub struct FocusHistory {
    /// Each pane once, with its server, its session id and latest known session name, most
    /// recent last. Pane and session ids are a server's own, so each is kept with its server.
    panes: Vec<(ServerId, PaneId, SessionId, String)>,
}

impl FocusHistory {
    pub fn record(&mut self, server: ServerId, pane: PaneId, session_id: SessionId, session: &str) {
        self.rename_session(server, session_id, session);
        if self
            .panes
            .last()
            .is_some_and(|(s, p, _, _)| *s == server && *p == pane)
        {
            return;
        }
        self.forget(server, pane);
        self.panes
            .push((server, pane, session_id, session.to_string()));
    }

    /// Update stored session names whenever a session is renamed so `last_pane` keeps working.
    pub fn rename_session(&mut self, server: ServerId, session_id: SessionId, session: &str) {
        for (s, _, sid, name) in &mut self.panes {
            if *s == server && *sid == session_id && name != session {
                name.clear();
                name.push_str(session);
            }
        }
    }

    /// Drop a pane that exited.
    pub fn forget(&mut self, server: ServerId, pane: PaneId) {
        self.panes
            .retain(|(s, p, _, _)| !(*s == server && *p == pane));
    }

    /// Whether any pane of `server` was focused.
    pub fn knows(&self, server: ServerId) -> bool {
        self.panes.iter().any(|(s, _, _, _)| *s == server)
    }

    /// Drop the panes of `server` that are not among `there`: they exited while the window was
    /// not connected to it.
    pub fn keep_only(&mut self, server: ServerId, there: &HashSet<PaneId>) {
        self.panes
            .retain(|(s, p, _, _)| *s != server || there.contains(p));
    }

    /// Drop every pane of a server the window no longer shows.
    pub fn forget_server(&mut self, server: ServerId) {
        self.panes.retain(|(s, _, _, _)| *s != server);
    }

    /// The pane focused most recently other than `current`, with its server and its session's
    /// name.
    pub fn last_before(
        &self,
        current: Option<(ServerId, PaneId)>,
    ) -> Option<(ServerId, PaneId, &str)> {
        self.panes
            .iter()
            .rev()
            .find(|(s, p, _, _)| Some((*s, *p)) != current)
            .map(|(s, p, _, session)| (*s, *p, session.as_str()))
    }

    /// Orders panes by focus: higher is more recent, `None` (the lowest) is never focused.
    pub fn rank(&self, server: ServerId, pane: PaneId) -> Option<usize> {
        self.panes
            .iter()
            .position(|(s, p, _, _)| *s == server && *p == pane)
    }
}
