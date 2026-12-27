//! Choosing which agent pane receives "send command output / hint to agent" (Slice 7A.1).
//!
//! An agent pane is one whose OSC 7501 status carries an `app=`, or where an agent told of its
//! session, as Claude does before its first prompt. Prefer agents in the source
//! pane's own tab (most recently focused first); otherwise offer every agent pane elsewhere.

use crate::focus_history::FocusHistory;
use crate::servers::ServerId;

use iskra_proto::{PaneId, PaneOverview, SessionOverview};

/// An agent pane that can receive the payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCandidate {
    pub pane: PaneId,
    pub cwd: Option<String>,
    /// `session · tab` for the picker.
    pub location: String,
    pub app: String,
    pub state: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetChoice {
    /// Send straight away.
    One(AgentCandidate),
    /// No agent in the source tab and several elsewhere: let the user pick.
    Pick(Vec<AgentCandidate>),
    None,
}

fn agent_app(p: &PaneOverview) -> Option<&str> {
    p.agent
        .as_ref()
        .and_then(|a| a.app.as_deref())
        .or_else(|| p.statuses.iter().find_map(|s| s.app.as_deref()))
        .or_else(|| p.agent_session.as_ref().map(|s| s.app.as_str()))
}

fn candidate(s: &SessionOverview, tab_name: &str, p: &PaneOverview) -> Option<AgentCandidate> {
    let app = agent_app(p)?;
    Some(AgentCandidate {
        pane: p.id,
        cwd: p.cwd.clone(),
        location: format!("{} · {}", s.name, tab_name),
        app: app.to_string(),
        state: p.agent.as_ref().map_or("idle", |a| a.display_state()),
    })
}

/// Pick the receiving agent for output from `source`, among the sessions of `server` that
/// `overview` lists: an agent never receives output from another machine (ADR-0029). `history`
/// prefers the agent focused most recently.
pub fn choose_target(
    overview: &[SessionOverview],
    server: ServerId,
    source: PaneId,
    history: &FocusHistory,
) -> TargetChoice {
    let by_recency = |list: &mut Vec<AgentCandidate>| {
        list.sort_by_key(|c| std::cmp::Reverse(history.rank(server, c.pane)));
    };
    // The source tab: the tab holding `source`, or the active tab when `source` is a popup.
    let source_tab = overview.iter().find_map(|s| {
        s.tabs
            .iter()
            .find(|t| t.panes.iter().any(|p| p.id == source))
            .or_else(|| {
                s.floating
                    .as_ref()
                    .filter(|f| f.id == source)
                    .and_then(|_| s.tabs.iter().find(|t| t.active))
            })
            .map(|t| (s, t))
    });
    if let Some((s, t)) = source_tab {
        let mut same: Vec<AgentCandidate> = t
            .panes
            .iter()
            .filter(|p| p.id != source)
            .filter_map(|p| candidate(s, &t.name, p))
            .collect();
        if !same.is_empty() {
            by_recency(&mut same);
            return TargetChoice::One(same.swap_remove(0));
        }
    }
    let mut all: Vec<AgentCandidate> = overview
        .iter()
        .filter(|s| !s.hidden)
        .flat_map(|s| {
            s.tabs.iter().flat_map(move |t| {
                t.panes
                    .iter()
                    .filter(move |p| p.id != source)
                    .filter_map(move |p| candidate(s, &t.name, p))
            })
        })
        .collect();
    by_recency(&mut all);
    match all.len() {
        0 => TargetChoice::None,
        1 => TargetChoice::One(all.swap_remove(0)),
        _ => TargetChoice::Pick(all),
    }
}

/// Pick the receiving agent for notes taken on `source`'s text: the agent itself when `source`
/// is an agent pane (the notes answer its own reply), otherwise as [`choose_target`].
pub fn choose_notes_target(
    overview: &[SessionOverview],
    server: ServerId,
    source: PaneId,
    history: &FocusHistory,
) -> TargetChoice {
    // The source pane in a tab, or the session's floating popup (shown over the active tab).
    let own = overview.iter().find_map(|s| {
        let in_tab = s.tabs.iter().find_map(|t| {
            t.panes
                .iter()
                .find(|p| p.id == source)
                .map(|p| (t.name.as_str(), p))
        });
        let floating = || {
            let f = s.floating.as_ref().filter(|f| f.id == source)?;
            let tab = s
                .tabs
                .iter()
                .find(|t| t.active)
                .map_or("popup", |t| &t.name);
            Some((tab, f))
        };
        in_tab
            .or_else(floating)
            .and_then(|(tab, p)| candidate(s, tab, p))
    });
    match own {
        Some(agent) => TargetChoice::One(agent),
        None => choose_target(overview, server, source, history),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{SessionId, TabId, TabOverview, WireAgentState, WireAgentStatus};

    fn pane(id: u64, app: Option<&str>) -> PaneOverview {
        PaneOverview {
            id: PaneId(id),
            title: String::new(),
            cwd: Some(format!("/w/{id}")),
            process: None,
            focused: false,
            floating: false,
            agent: app.map(|a| WireAgentStatus {
                state: WireAgentState::Done,
                kind: None,
                progress: None,
                app: Some(a.to_string()),
                title: None,
                message: String::new(),
                id: None,
                updated_at_ms: 0,
                state_since_ms: 0,
                quiet_since_ms: None,
            }),
            statuses: Vec::new(),
            agent_session: None,
            state_keys: Vec::new(),
            rpc_methods: Vec::new(),
        }
    }

    fn tab(id: u64, panes: Vec<PaneOverview>) -> TabOverview {
        TabOverview {
            id: TabId(id),
            index: id as usize,
            name: format!("t{id}"),
            active: id == 1,
            zoomed: false,
            active_pane: panes[0].id,
            agent: None,
            panes,
        }
    }

    fn session(name: &str, hidden: bool, tabs: Vec<TabOverview>) -> SessionOverview {
        SessionOverview {
            id: SessionId(1),
            name: name.to_string(),
            cwd: None,
            active_tab: tabs[0].id,
            focused_pane: tabs[0].panes[0].id,
            cols: 80,
            rows: 24,
            attached_clients: 1,
            hidden,
            last_used: false,
            tabs,
            floating: None,
        }
    }

    fn pane_of(choice: &TargetChoice) -> Option<u64> {
        match choice {
            TargetChoice::One(c) => Some(c.pane.0),
            _ => None,
        }
    }

    #[test]
    fn an_agent_that_only_told_of_its_session_is_found() {
        let mut started = pane(2, None);
        started.agent_session = Some(iskra_proto::WireAgentSession {
            app: "claude-code".to_string(),
            id: "abc-1".to_string(),
            transcript: None,
            cwd: None,
        });
        let ov = vec![session(
            "main",
            false,
            vec![tab(1, vec![pane(1, None), started])],
        )];
        let rec = FocusHistory::default();
        let found = choose_target(&ov, ServerId::HOME, PaneId(1), &rec);
        assert_eq!(pane_of(&found), Some(2));
    }

    #[test]
    fn prefers_most_recently_focused_agent_in_source_tab() {
        let ov = vec![session(
            "main",
            false,
            vec![
                tab(
                    1,
                    vec![
                        pane(1, None),
                        pane(2, Some("claude-code")),
                        pane(3, Some("codex")),
                    ],
                ),
                tab(2, vec![pane(4, Some("claude-code"))]),
            ],
        )];
        let mut rec = FocusHistory::default();
        rec.record(ServerId::HOME, PaneId(2), SessionId(1), "main");
        rec.record(ServerId::HOME, PaneId(3), SessionId(1), "main");
        assert_eq!(
            pane_of(&choose_target(&ov, ServerId::HOME, PaneId(1), &rec)),
            Some(3)
        );
        rec.record(ServerId::HOME, PaneId(2), SessionId(1), "main");
        assert_eq!(
            pane_of(&choose_target(&ov, ServerId::HOME, PaneId(1), &rec)),
            Some(2)
        );
    }

    #[test]
    fn never_targets_the_source_pane_itself() {
        let ov = vec![session(
            "main",
            false,
            vec![tab(1, vec![pane(1, Some("claude-code")), pane(2, None)])],
        )];
        assert_eq!(
            choose_target(&ov, ServerId::HOME, PaneId(1), &FocusHistory::default()),
            TargetChoice::None
        );
    }

    #[test]
    fn notes_go_back_to_the_agent_they_quote() {
        let ov = vec![session(
            "main",
            false,
            vec![tab(
                1,
                vec![
                    pane(1, Some("claude-code")),
                    pane(2, None),
                    pane(3, Some("codex")),
                ],
            )],
        )];
        let mut rec = FocusHistory::default();
        rec.record(ServerId::HOME, PaneId(3), SessionId(1), "main");
        assert_eq!(
            pane_of(&choose_notes_target(&ov, ServerId::HOME, PaneId(1), &rec)),
            Some(1)
        );
        // Notes on a plain pane's text go to an agent the way command output does.
        assert_eq!(
            pane_of(&choose_notes_target(&ov, ServerId::HOME, PaneId(2), &rec)),
            Some(3)
        );
    }

    #[test]
    fn notes_on_a_popup_agent_go_back_to_it() {
        let mut s = session(
            "main",
            false,
            vec![tab(1, vec![pane(1, Some("codex")), pane(2, None)])],
        );
        let mut popup = pane(9, Some("claude-code"));
        popup.floating = true;
        s.floating = Some(popup);
        let ov = vec![s];
        assert_eq!(
            pane_of(&choose_notes_target(
                &ov,
                ServerId::HOME,
                PaneId(9),
                &FocusHistory::default()
            )),
            Some(9)
        );
    }

    #[test]
    fn falls_back_to_other_tabs_and_picks_when_ambiguous() {
        let one = vec![session(
            "main",
            false,
            vec![
                tab(1, vec![pane(1, None)]),
                tab(2, vec![pane(4, Some("claude-code"))]),
            ],
        )];
        assert_eq!(
            pane_of(&choose_target(
                &one,
                ServerId::HOME,
                PaneId(1),
                &FocusHistory::default()
            )),
            Some(4)
        );

        let many = vec![
            session(
                "main",
                false,
                vec![
                    tab(1, vec![pane(1, None)]),
                    tab(2, vec![pane(4, Some("claude-code"))]),
                ],
            ),
            session("other", false, vec![tab(3, vec![pane(5, Some("codex"))])]),
            session("test", true, vec![tab(4, vec![pane(6, Some("codex"))])]),
        ];
        match choose_target(&many, ServerId::HOME, PaneId(1), &FocusHistory::default()) {
            TargetChoice::Pick(c) => {
                let ids: Vec<u64> = c.iter().map(|c| c.pane.0).collect();
                assert_eq!(ids.len(), 2);
                assert!(!ids.contains(&6), "hidden sessions are never offered");
                assert_eq!(c[0].location.split(" · ").count(), 2);
            }
            other => panic!("expected Pick, got {other:?}"),
        }
    }
}
