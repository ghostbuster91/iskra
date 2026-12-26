//! The arrangement of the panes as it is saved (ADR-0036): the one on screen, and for a moment also
//! the panes whose program was killed. At logout systemd ends the panes together with the daemon,
//! and a layout without them must not replace the real one.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use iskra_proto::{PaneId, SessionId, TabId};

use crate::layout::{RemoveOutcome, SplitNode};
use crate::restore::{SavedNode, SavedPane, SavedSession, SavedTab, SavedViewport};

/// How long a pane stays in the saved layout after its program was killed, or may have been.
const KEEP_KILLED: Duration = Duration::from_secs(5);

/// A session as it is saved, with its panes by id.
#[derive(Clone)]
pub(crate) struct SessionLayout {
    pub(crate) id: SessionId,
    pub(crate) name: String,
    pub(crate) cwd: Option<String>,
    pub(crate) size_pinned: bool,
    pub(crate) last_attached: u64,
    pub(crate) viewport: SavedViewport,
    /// Index into `tabs`.
    pub(crate) active_tab: usize,
    pub(crate) tabs: Vec<TabLayout>,
}

#[derive(Clone)]
pub(crate) struct TabLayout {
    pub(crate) id: TabId,
    pub(crate) slot: usize,
    /// Only a name the user gave.
    pub(crate) name: Option<String>,
    pub(crate) zoomed: bool,
    pub(crate) tree: SplitNode,
    pub(crate) active_pane: PaneId,
}

impl SessionLayout {
    fn remove(&mut self, pane: PaneId) {
        let Some(i) = self.tabs.iter().position(|t| t.tree.contains(pane)) else {
            return;
        };
        let tab = &mut self.tabs[i];
        match tab.tree.remove(pane) {
            RemoveOutcome::NotFound => {}
            RemoveOutcome::Empty => {
                self.tabs.remove(i);
                if i <= self.active_tab {
                    self.active_tab = self.active_tab.saturating_sub(1);
                }
            }
            RemoveOutcome::Removed { next_focus } => {
                if tab.active_pane == pane {
                    tab.active_pane = next_focus;
                    tab.zoomed = false;
                }
            }
        }
    }

    fn to_saved(&self, pane: &impl Fn(PaneId) -> SavedPane) -> SavedSession {
        let tab = |t: &TabLayout| SavedTab {
            slot: t.slot,
            name: t.name.clone(),
            zoomed: t.zoomed,
            active_pane: {
                let panes = t.tree.panes();
                panes.iter().position(|&p| p == t.active_pane).unwrap_or(0)
            },
            layout: SavedNode::of(&t.tree, pane),
        };
        SavedSession {
            name: self.name.clone(),
            cwd: self.cwd.clone(),
            size_pinned: self.size_pinned,
            last_attached: self.last_attached,
            viewport: self.viewport,
            active_tab: self.active_tab,
            tabs: self.tabs.iter().map(tab).collect(),
        }
    }
}

/// A session some of whose panes were killed just now.
struct Kept {
    /// As it was with them, and without those that were closed since.
    layout: SessionLayout,
    killed: Vec<Killed>,
}

struct Killed {
    id: PaneId,
    pane: SavedPane,
    until: Instant,
}

impl Kept {
    /// Whether `open` is this session without the panes that were killed. Otherwise somebody has
    /// changed it since, and nobody does that at logout.
    fn is_of(&self, open: Option<&SessionLayout>) -> bool {
        let killed = |pane: &PaneId| self.killed.iter().any(|k| k.id == *pane);
        let left = self.layout.tabs.iter().filter_map(|t| {
            let mut panes = t.tree.panes();
            panes.retain(|p| !killed(p));
            (!panes.is_empty()).then_some((t.id, panes))
        });
        let open = open.into_iter().flat_map(|s| &s.tabs);
        left.eq(open.map(|t| (t.id, t.tree.panes())))
    }

    /// Take over what has nothing to do with the panes.
    fn update(&mut self, open: &SessionLayout) {
        for tab in &mut self.layout.tabs {
            if let Some(open) = open.tabs.iter().find(|t| t.id == tab.id) {
                tab.name.clone_from(&open.name);
            }
        }
        self.layout = SessionLayout {
            active_tab: self.layout.active_tab,
            tabs: std::mem::take(&mut self.layout.tabs),
            ..open.clone()
        };
    }

    /// Forget the panes whose time is over. False when none is left.
    fn expire(&mut self, now: Instant) -> bool {
        let layout = &mut self.layout;
        self.killed.retain(|k| {
            let stays = now < k.until;
            if !stays {
                layout.remove(k.id);
            }
            stays
        });
        !self.killed.is_empty()
    }
}

#[derive(Default)]
pub(crate) struct KeptPanes {
    sessions: HashMap<SessionId, Kept>,
    /// Where each pane was when it was opened, or the sessions were saved last. A process that
    /// ended has no directory any more.
    dirs: HashMap<PaneId, String>,
}

impl KeptPanes {
    pub(crate) fn opened(&mut self, pane: PaneId, dir: String) {
        self.dirs.insert(pane, dir);
    }

    /// The program of `id` was killed, or may have been. `session` still has the pane.
    pub(crate) fn killed(
        &mut self,
        session: SessionLayout,
        id: PaneId,
        mut pane: SavedPane,
        now: Instant,
    ) {
        pane.cwd = pane.cwd.or_else(|| self.dirs.get(&id).cloned());
        let killed = Killed {
            id,
            pane,
            until: now + KEEP_KILLED,
        };
        match self.sessions.get_mut(&session.id) {
            Some(kept) if kept.is_of(Some(&session)) => kept.killed.push(killed),
            _ => {
                let kept = Kept {
                    layout: session,
                    killed: vec![killed],
                };
                self.sessions.insert(kept.layout.id, kept);
            }
        }
    }

    /// Somebody closed `pane`, or left the shell in it.
    pub(crate) fn closed(&mut self, session: SessionId, pane: PaneId) {
        if let Some(kept) = self.sessions.get_mut(&session) {
            kept.layout.remove(pane);
        }
    }

    /// Somebody closed the whole session.
    pub(crate) fn session_closed(&mut self, session: SessionId) {
        self.sessions.remove(&session);
    }

    /// The sessions as they are to be saved, when those in `open` are open.
    pub(crate) fn describe(
        &mut self,
        open: Vec<SessionLayout>,
        pane: impl Fn(PaneId) -> SavedPane,
        now: Instant,
    ) -> Vec<SavedSession> {
        self.sessions.retain(|id, kept| {
            let open = open.iter().find(|s| s.id == *id);
            let stays = kept.is_of(open) && kept.expire(now);
            if let (true, Some(open)) = (stays, open) {
                kept.update(open);
            }
            stays
        });
        let ids = open.iter().map(|s| s.id);
        let mut ids: Vec<SessionId> = ids.chain(self.sessions.keys().copied()).collect();
        ids.sort_by_key(|id| id.0);
        ids.dedup();

        let mut dirs = HashMap::new();
        let mut saved = Vec::new();
        for id in ids {
            let kept = self.sessions.get(&id);
            let Some(layout) = kept
                .map(|k| &k.layout)
                .or_else(|| open.iter().find(|s| s.id == id))
            else {
                continue;
            };
            let killed = kept.map_or(&[][..], |k| &k.killed);
            let panes: HashMap<PaneId, SavedPane> = layout
                .tabs
                .iter()
                .flat_map(|t| t.tree.panes())
                .map(|id| {
                    let was = killed.iter().find(|k| k.id == id);
                    (id, was.map_or_else(|| pane(id), |k| k.pane.clone()))
                })
                .collect();
            saved.push(layout.to_saved(&|id| panes.get(&id).cloned().unwrap_or_default()));
            dirs.extend(panes.into_iter().filter_map(|(id, p)| Some((id, p.cwd?))));
        }
        self.dirs = dirs;
        saved
    }
}

#[cfg(test)]
mod tests {
    use iskra_proto::{SplitAxis, WireViewport};

    use super::*;

    const WORK: SessionId = SessionId(1);

    /// A session with a tab for each of `tabs`, whose panes are side by side.
    fn session(tabs: &[&[u64]]) -> SessionLayout {
        let tab = |(i, panes): (usize, &&[u64])| TabLayout {
            id: TabId(panes[0] / 10),
            slot: i + 1,
            name: None,
            zoomed: false,
            tree: panes[1..]
                .iter()
                .fold(SplitNode::leaf(PaneId(panes[0])), |left, &p| {
                    let right = SplitNode::leaf(PaneId(p));
                    SplitNode::split_of(SplitAxis::Horizontal, 0.5, left, right)
                }),
            active_pane: PaneId(panes[0]),
        };
        SessionLayout {
            id: WORK,
            name: "work".to_string(),
            cwd: None,
            size_pinned: false,
            last_attached: 0,
            viewport: WireViewport::for_grid(80, 24, 8, 16).into(),
            active_tab: 0,
            tabs: tabs.iter().enumerate().map(tab).collect(),
        }
    }

    fn pane(id: PaneId) -> SavedPane {
        SavedPane {
            cwd: Some(id.0.to_string()),
            agent: None,
        }
    }

    /// The panes of each tab that is saved when `open` is.
    fn saved(kept: &mut KeptPanes, open: &[SessionLayout], now: Instant) -> Vec<Vec<String>> {
        let sessions = kept.describe(open.to_vec(), pane, now);
        let tabs = sessions.iter().flat_map(|s| &s.tabs);
        tabs.map(|t| {
            let mut dirs = Vec::new();
            t.layout.build(&mut |p| {
                dirs.extend(p.cwd.clone());
                None
            });
            dirs
        })
        .collect()
    }

    #[test]
    fn a_killed_pane_stays_for_a_moment_and_holds_up_nothing_else() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut kept = KeptPanes::default();
        let nothing: Vec<Vec<String>> = Vec::new();

        // All of them one after the other, as at logout; the directory of the last is gone already.
        assert_eq!(
            saved(&mut kept, &[session(&[&[10, 11], &[20]])], at(0)),
            [vec!["10", "11"], vec!["20"]]
        );
        kept.killed(
            session(&[&[10, 11], &[20]]),
            PaneId(10),
            pane(PaneId(10)),
            at(0),
        );
        kept.killed(
            session(&[&[11], &[20]]),
            PaneId(20),
            pane(PaneId(20)),
            at(2),
        );
        kept.killed(session(&[&[11]]), PaneId(11), SavedPane::default(), at(2));
        assert_eq!(saved(&mut kept, &[], at(4)), [vec!["10", "11"], vec!["20"]]);
        // Each for as long as the others.
        assert_eq!(saved(&mut kept, &[], at(5)), [["11"], ["20"]]);
        assert_eq!(saved(&mut kept, &[], at(7)), nothing);

        // What somebody does meanwhile counts at once.
        let killed = |kept: &mut KeptPanes| {
            kept.killed(
                session(&[&[10, 11], &[20]]),
                PaneId(20),
                pane(PaneId(20)),
                at(0),
            );
        };
        killed(&mut kept);
        kept.closed(WORK, PaneId(10));
        assert_eq!(
            saved(&mut kept, &[session(&[&[11]])], at(1)),
            [["11"], ["20"]]
        );
        assert_eq!(
            saved(&mut kept, &[session(&[&[11, 12]])], at(1)),
            [["11", "12"]]
        );
        killed(&mut kept);
        kept.session_closed(WORK);
        assert_eq!(saved(&mut kept, &[], at(1)), nothing);

        killed(&mut kept);
        let mut renamed = session(&[&[10, 11]]);
        renamed.name = "renamed".to_string();
        let sessions = kept.describe(vec![renamed], pane, at(1));
        assert_eq!(
            (sessions[0].name.as_str(), sessions[0].tabs.len()),
            ("renamed", 2)
        );
    }
}
