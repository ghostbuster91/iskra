//! Native GPU collapsible Agent Sidebar (`PinnedDock`) and fuzzy Session/Workspace Switcher.
//!
//! Pure state machine + row projection over the `SessionOverview` snapshots each server the
//! window talks to pushes (ADR-0029). Zero I/O, zero PTYs — every interaction emits a typed
//! `SidebarCommand`.

use crate::input::InputMods;
use crate::servers::ServerId;
use iskra_config::{MAX_SIDEBAR_WIDTH_COLS, MIN_SIDEBAR_WIDTH_COLS};
use iskra_proto::{PaneId, SessionOverview, TabId, TabOverview, WireAgentState, WireAgentStatus};
use iskra_vt::Key;

/// One server's part of the sidebar: its sessions, grouped under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSessions {
    pub server: ServerId,
    /// The host shown before its session names; `None` for the window's home server.
    pub host: Option<String>,
    /// Its name in a row that creates a session there: its host, or `this machine`.
    pub label: String,
    /// Why it shows no sessions (connecting, lost, refused); `None` while it is connected.
    pub status: Option<String>,
    pub sessions: Vec<SessionOverview>,
}

impl ServerSessions {
    /// The window's own server, connected, with `sessions`.
    pub fn home(sessions: Vec<SessionOverview>) -> Vec<Self> {
        vec![Self {
            server: ServerId::HOME,
            host: None,
            label: "this machine".to_string(),
            status: None,
            sessions,
        }]
    }

    /// A row for the server itself: a host with nothing to show says why.
    fn host_row_status(&self) -> Option<String> {
        self.host.as_ref()?;
        match &self.status {
            Some(status) => Some(status.clone()),
            None if self.sessions.is_empty() => Some("no sessions".to_string()),
            None => None,
        }
    }

    fn host_matches(&self, needle: &str) -> bool {
        needle.is_empty()
            || self
                .host
                .as_deref()
                .is_some_and(|h| contains_ascii_icase(h, needle))
    }
}

/// `host:rest` where `host` is one of `hosts` (any case): that host's server, and `rest`.
/// Session names may hold `:` too, so a prefix that names no host is not one.
pub fn split_host_prefix<'a, 'h>(
    text: &'a str,
    hosts: impl IntoIterator<Item = (ServerId, &'h str)>,
) -> Option<(ServerId, &'a str)> {
    hosts.into_iter().find_map(|(server, host)| {
        let prefix = text.get(..host.len())?;
        let rest = text[host.len()..].strip_prefix(':')?;
        prefix.eq_ignore_ascii_case(host).then_some((server, rest))
    })
}

/// What the filter asks for: rows of one server when it starts with `host:`, and a needle.
struct Filter<'a> {
    /// The server `host:` named.
    scope: Option<ServerId>,
    /// The rest, trimmed: the name a new session would get.
    name: &'a str,
    /// `name` in lower case, matched against rows.
    needle: String,
}

impl Filter<'_> {
    /// Whether rows of `srv` may show at all.
    fn admits(&self, srv: &ServerSessions) -> bool {
        self.scope.is_none_or(|s| s == srv.server)
    }

    /// Whether the row of a host with nothing to show shows: the needle is in its name, or
    /// `host:` names it and either the host is not connected or nothing follows. A connected
    /// host named with a session name gets the offer to create it there instead.
    fn shows_host_row(&self, srv: &ServerSessions) -> bool {
        match self.scope {
            Some(_) => self.needle.is_empty() || srv.status.is_some(),
            None => srv.host_matches(&self.needle),
        }
    }

    /// Whether every session of `srv` matches because the needle is in its host's name.
    fn matches_all_of(&self, srv: &ServerSessions) -> bool {
        self.scope.is_none()
            && !self.needle.is_empty()
            && srv.host.is_some()
            && srv.host_matches(&self.needle)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarTarget {
    /// A host with nothing to show; selecting it tries to reach it again.
    Host {
        server: ServerId,
    },
    Session {
        server: ServerId,
        name: String,
    },
    Tab {
        server: ServerId,
        session_name: String,
        tab_id: TabId,
        tab_index: usize,
    },
    /// Create session `name` on `server` and show it.
    NewSession {
        server: ServerId,
        name: String,
    },
}

// Rows are rebuilt per overview into one short-lived `Vec`; boxing the tab row would only add
// an allocation per tab.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarRow {
    /// A host that shows no sessions, and why.
    Host {
        server: ServerId,
        host: String,
        status: String,
    },
    Session {
        server: ServerId,
        /// Shown before `name` for a server other than the window's own.
        host: Option<String>,
        name: String,
        active: bool,
        tab_count: usize,
        attached_clients: u32,
    },
    Tab {
        server: ServerId,
        session_name: String,
        tab_id: TabId,
        tab_index: usize,
        name: String,
        pane_count: usize,
        active_in_session: bool,
        is_current: bool,
        agent: Option<WireAgentStatus>,
        process: Option<String>,
        /// Pane in this tab whose agent is `waiting` for the user (reply target).
        waiting_pane: Option<PaneId>,
    },
    /// The switcher's offer to create session `name` on a server, named `label`.
    NewSession {
        server: ServerId,
        label: String,
        name: String,
    },
}

impl SidebarRow {
    pub fn target(&self) -> SidebarTarget {
        match self {
            Self::Host { server, .. } => SidebarTarget::Host { server: *server },
            Self::Session { server, name, .. } => SidebarTarget::Session {
                server: *server,
                name: name.clone(),
            },
            Self::Tab {
                server,
                session_name,
                tab_id,
                tab_index,
                ..
            } => SidebarTarget::Tab {
                server: *server,
                session_name: session_name.clone(),
                tab_id: *tab_id,
                tab_index: *tab_index,
            },
            Self::NewSession { server, name, .. } => SidebarTarget::NewSession {
                server: *server,
                name: name.clone(),
            },
        }
    }

    pub fn server(&self) -> ServerId {
        match self {
            Self::Host { server, .. }
            | Self::Session { server, .. }
            | Self::Tab { server, .. }
            | Self::NewSession { server, .. } => *server,
        }
    }

    /// The session the row belongs to; none for a host row or one that creates a session.
    pub fn session_name(&self) -> Option<&str> {
        match self {
            Self::Host { .. } | Self::NewSession { .. } => None,
            Self::Session { name, .. } => Some(name),
            Self::Tab { session_name, .. } => Some(session_name),
        }
    }

    /// A session row's name as shown: `host:name` on a server other than the window's own.
    pub fn session_label(host: Option<&str>, name: &str) -> String {
        match host {
            Some(host) => format!("{host}:{name}"),
            None => name.to_string(),
        }
    }
}

/// Clickable sidebar row hitbox in physical surface pixels.
#[derive(Debug, Clone)]
pub struct SidebarHitbox {
    pub target: SidebarTarget,
    pub x0: f32,
    pub x1: f32,
    pub y0: f32,
    pub y1: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarCommand {
    None,
    Redraw,
    Unfocus,
    CloseSwitcher,
    ToggleDock,
    SelectTarget(SidebarTarget),
    NewTab {
        server: ServerId,
        session: String,
    },
    /// Close the selected tab or session.
    CloseRow,
    /// Ask the agent of the selected tab to merge its worktree.
    MergeWorktree,
    /// Encode the key being handled and send it to this waiting agent's pane, verified against
    /// the observed `state_since_ms` so a late keystroke never answers a newer prompt.
    ReplyKey {
        server: ServerId,
        pane: PaneId,
        state_since_ms: u64,
    },
}

/// Most lines of a waiting agent's screen shown under the sidebar rows.
pub const REPLY_PREVIEW_LINES: usize = 10;

/// Compact "time in state" label: `12s`, `4m`, `2h05m`, `3d`.
pub fn format_elapsed(now_ms: u64, since_ms: u64) -> String {
    let secs = now_ms.saturating_sub(since_ms) / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Keep the bottom of a captured screen that fits the preview: drop trailing blank lines,
/// strip box-drawing borders and whitespace so narrow sidebars keep the useful text.
pub fn preview_lines(captured: &str) -> Vec<String> {
    let lines: Vec<String> = captured
        .lines()
        .map(|l| {
            l.trim()
                .trim_matches(|c: char| matches!(c, '│' | '┃' | '║' | '|'))
                .trim()
                .to_string()
        })
        .collect();
    let end = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(0, |i| i + 1);
    let mut kept: Vec<String> = lines[..end]
        .iter()
        .rev()
        .filter(|l| {
            !l.chars().all(|c| {
                matches!(
                    c,
                    '─' | '━' | '═' | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘'
                )
            })
        })
        .take(REPLY_PREVIEW_LINES)
        .cloned()
        .collect();
    kept.reverse();
    kept
}

/// Glyph for a status: `◌` for a stalled `working` agent, else [`agent_state_glyph`].
pub fn agent_status_glyph(st: &WireAgentStatus) -> &'static str {
    if st.is_stalled() {
        "◌"
    } else {
        agent_state_glyph(st.state)
    }
}

/// Start of the time label: time in state, or since the last status report for a stalled agent.
pub fn agent_status_since(st: &WireAgentStatus) -> u64 {
    st.age_since_ms()
}

/// Time label next to the glyph: time in state, or `stalled 12m` (since the last status report)
/// for a stalled agent.
pub fn agent_status_elapsed(now_ms: u64, st: &WireAgentStatus) -> String {
    let elapsed = format_elapsed(now_ms, agent_status_since(st));
    if st.is_stalled() {
        format!("stalled {elapsed}")
    } else {
        elapsed
    }
}

pub fn agent_state_glyph(state: WireAgentState) -> &'static str {
    match state {
        WireAgentState::Working => "●",
        WireAgentState::Waiting => "◆",
        WireAgentState::Done => "✓",
        WireAgentState::Error => "!",
        WireAgentState::Idle => "·",
    }
}

fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len())
        .any(|w| w.iter().zip(n).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

fn tab_process(t: &TabOverview) -> Option<&str> {
    t.panes
        .iter()
        .find(|p| p.id == t.active_pane)
        .or_else(|| t.panes.first())
        .and_then(|p| p.process.as_deref())
}

fn tab_waiting_target(t: &TabOverview) -> Option<(PaneId, u64)> {
    t.panes.iter().find_map(|p| {
        let st = p.agent.as_ref()?;
        (st.state == WireAgentState::Waiting).then_some((p.id, st.state_since_ms))
    })
}

fn tab_waiting_pane(t: &TabOverview) -> Option<PaneId> {
    tab_waiting_target(t).map(|(p, _)| p)
}

/// The tab's agent pane: the active pane if it runs an agent, else the first that does, else the
/// active pane.
pub fn tab_agent_pane(t: &TabOverview) -> PaneId {
    let mut agents = t
        .panes
        .iter()
        .filter(|p| p.agent_session.is_some() || p.agent.is_some())
        .map(|p| p.id);
    let first = agents.clone().next();
    agents
        .find(|id| *id == t.active_pane)
        .or(first)
        .unwrap_or(t.active_pane)
}

fn tab_matches_filter(t: &TabOverview, sess_matches: bool, needle: &str) -> bool {
    if sess_matches || needle.is_empty() {
        return true;
    }
    contains_ascii_icase(&t.name, needle)
        || tab_process(t).is_some_and(|p| contains_ascii_icase(p, needle))
        || t.agent.as_ref().is_some_and(|a| {
            a.state.as_str().contains(needle)
                || a.display_state().contains(needle)
                || contains_ascii_icase(&a.message, needle)
                || a.title
                    .as_deref()
                    .is_some_and(|ti| contains_ascii_icase(ti, needle))
                || a.app
                    .as_deref()
                    .is_some_and(|ap| contains_ascii_icase(ap, needle))
                || a.id
                    .as_deref()
                    .is_some_and(|id| contains_ascii_icase(id, needle))
                || a.kind.is_some_and(|k| k.as_str().contains(needle))
        })
}

/// What the keyboard talks to, below modal prompts and overlays. Which pane `Pane` means is the
/// server's to say (`AppCore::focused_pane`); it keeps that pane while the sidebar has the focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFocus {
    Pane,
    /// The docked sidebar, which is then open.
    Sidebar,
    /// The modal session/workspace switcher.
    Switcher,
}

pub struct SidebarState {
    pub open: bool,
    /// Changed only by [`Self::focus_dock`], [`Self::open_switcher`] and [`Self::focus_pane`].
    focus: KeyFocus,
    pub width_cols: u16,
    /// Each server's sessions, the window's own first.
    pub overview: Vec<ServerSessions>,
    /// The server whose session the window shows; `current_session` arguments name one of its.
    pub shown: ServerId,
    pub selected_idx: usize,
    /// `focus_dock`/`open_switcher` was called before a fresh `OverviewUpdate` arrived; jump to
    /// the active tab on the next non-empty overview unless the user already moved the cursor.
    pending_select_current: bool,
    pub filter: String,
    pub filtering: bool,
    /// Pane (its server, and its observed `state_since_ms`) receiving every key (`r` on a
    /// waiting agent) until `Escape`.
    pub replying: Option<(ServerId, PaneId, u64)>,
    /// Captured tail of the selected waiting agent's screen.
    pub preview: Option<((ServerId, PaneId), Vec<String>)>,
}

impl SidebarState {
    pub fn new(open: bool, width_cols: u16) -> Self {
        Self {
            open,
            focus: KeyFocus::Pane,
            width_cols: width_cols.clamp(MIN_SIDEBAR_WIDTH_COLS, MAX_SIDEBAR_WIDTH_COLS),
            overview: Vec::new(),
            shown: ServerId::HOME,
            selected_idx: 0,
            pending_select_current: false,
            filter: String::new(),
            filtering: false,
            replying: None,
            preview: None,
        }
    }

    /// Every session of every server, with its server.
    pub fn sessions(&self) -> impl Iterator<Item = (ServerId, &SessionOverview)> {
        self.overview
            .iter()
            .flat_map(|srv| srv.sessions.iter().map(move |s| (srv.server, s)))
    }

    /// Waiting agent pane (its server, and its `state_since_ms`) under the cursor while the dock
    /// has keyboard focus.
    ///
    /// Walks `self.overview` without allocating `SidebarRow`s because the event loop checks this
    /// on every tick while the dock is focused. It counts rows as [`Self::visible_rows`] does.
    pub fn selected_waiting_target(
        &self,
        _current_session: &str,
    ) -> Option<(ServerId, PaneId, u64)> {
        if !self.dock_focused() {
            return None;
        }
        let filter = self.filter();
        let needle = filter.needle.as_str();
        let mut row_idx = 0usize;
        for srv in self.overview.iter().filter(|srv| filter.admits(srv)) {
            if srv.host_row_status().is_some() {
                if filter.shows_host_row(srv) {
                    if row_idx == self.selected_idx {
                        return None;
                    }
                    row_idx += 1;
                }
                continue;
            }
            let host_matches = filter.matches_all_of(srv);
            for s in &srv.sessions {
                let sess_matches =
                    needle.is_empty() || host_matches || contains_ascii_icase(&s.name, needle);
                let mut session_emitted = false;
                if sess_matches {
                    if row_idx == self.selected_idx {
                        return None;
                    }
                    row_idx += 1;
                    session_emitted = true;
                }
                for t in &s.tabs {
                    if !tab_matches_filter(t, sess_matches, needle) {
                        continue;
                    }
                    if !session_emitted {
                        if row_idx == self.selected_idx {
                            return None;
                        }
                        row_idx += 1;
                        session_emitted = true;
                    }
                    if row_idx == self.selected_idx {
                        return tab_waiting_target(t).map(|(p, since)| (srv.server, p, since));
                    }
                    row_idx += 1;
                }
            }
        }
        None
    }

    /// Waiting agent pane, and its server, under the cursor while the dock has keyboard focus.
    pub fn selected_waiting_pane(&self, current_session: &str) -> Option<(ServerId, PaneId)> {
        self.selected_waiting_target(current_session)
            .map(|(srv, p, _)| (srv, p))
    }

    pub fn selected_row(&self, current_session: &str) -> Option<SidebarRow> {
        self.visible_rows(current_session)
            .into_iter()
            .nth(self.selected_idx)
    }

    /// The tab whose row is selected, and its server; `None` on a session or host row.
    pub fn selected_tab(&self, current_session: &str) -> Option<(ServerId, &TabOverview)> {
        match self.selected_row(current_session)? {
            SidebarRow::Tab { server, tab_id, .. } => self
                .overview
                .iter()
                .filter(|srv| srv.server == server)
                .flat_map(|srv| &srv.sessions)
                .flat_map(|s| &s.tabs)
                .find(|t| t.id == tab_id)
                .map(|t| (server, t)),
            SidebarRow::Session { .. }
            | SidebarRow::Host { .. }
            | SidebarRow::NewSession { .. } => None,
        }
    }

    /// Drop reply mode and the preview once they no longer match the selected waiting pane.
    pub fn sync_reply_target(&mut self, current_session: &str) {
        let target = self.selected_waiting_target(current_session);
        if self.replying.is_some() && self.replying != target {
            self.replying = None;
        }
        if self.preview.as_ref().map(|(p, _)| *p) != target.map(|(srv, p, _)| (srv, p)) {
            self.preview = None;
        }
    }

    pub fn needs_subscription(&self) -> bool {
        self.open || self.switcher_open()
    }

    pub fn captures_keys(&self) -> bool {
        self.focus != KeyFocus::Pane
    }

    pub fn dock_focused(&self) -> bool {
        self.focus == KeyFocus::Sidebar
    }

    pub fn switcher_open(&self) -> bool {
        self.focus == KeyFocus::Switcher
    }

    pub fn width_px(&self, cell_width: f32, viewport_w: f32) -> f32 {
        if !self.open {
            return 0.0;
        }
        let wanted = (self.width_cols as f32 * cell_width).round();
        wanted.clamp(
            cell_width * 12.0,
            Self::max_width_px(cell_width, viewport_w),
        )
    }

    fn max_width_px(cell_width: f32, viewport_w: f32) -> f32 {
        (viewport_w * 0.42).floor().max(cell_width * 12.0)
    }

    /// Widen or narrow the dock by `delta` columns, starting from the width on screen: a window
    /// too narrow for `width_cols` shows less. Returns whether `width_cols` changed.
    pub fn resize_by(&mut self, delta: i16, cell_width: f32, viewport_w: f32) -> bool {
        let fits = (Self::max_width_px(cell_width, viewport_w) / cell_width).floor() as u16;
        let max = fits.clamp(MIN_SIDEBAR_WIDTH_COLS, MAX_SIDEBAR_WIDTH_COLS);
        let next = self
            .width_cols
            .min(max)
            .saturating_add_signed(delta)
            .clamp(MIN_SIDEBAR_WIDTH_COLS, max);
        std::mem::replace(&mut self.width_cols, next) != next
    }

    pub fn set_overview(&mut self, overview: Vec<ServerSessions>, current_session: &str) {
        let prev_target = self
            .visible_rows(current_session)
            .get(self.selected_idx)
            .map(SidebarRow::target);
        self.overview = overview;
        let rows = self.visible_rows(current_session);
        if self.pending_select_current && rows.iter().any(|r| !matches!(r, SidebarRow::Host { .. }))
        {
            let _ = self.select_current(current_session);
            self.pending_select_current = false;
        } else if let Some(prev) = prev_target
            && let Some(pos) = rows
                .iter()
                .position(|r| same_row_identity(&r.target(), &prev))
        {
            self.selected_idx = pos;
        } else if rows.is_empty() {
            self.selected_idx = 0;
        } else if self.selected_idx >= rows.len() {
            self.selected_idx = rows.len() - 1;
        }
        self.sync_reply_target(current_session);
    }

    pub fn open_switcher(&mut self, current_session: &str) {
        let was_subscribed = self.needs_subscription();
        self.focus = KeyFocus::Switcher;
        self.replying = None;
        self.preview = None;
        self.filter.clear();
        self.filtering = true;
        let found = self.select_current(current_session);
        self.pending_select_current = !was_subscribed || !found;
    }

    pub fn focus_dock(&mut self, current_session: &str) {
        let was_subscribed = self.needs_subscription();
        self.open = true;
        self.focus = KeyFocus::Sidebar;
        self.replying = None;
        self.preview = None;
        self.filter.clear();
        self.filtering = false;
        let found = self.select_current(current_session);
        self.pending_select_current = !was_subscribed || !found;
    }

    /// Give the keyboard back to the pane, closing the switcher if it is open.
    pub fn focus_pane(&mut self) {
        self.focus = KeyFocus::Pane;
        self.pending_select_current = false;
        self.filtering = false;
        self.replying = None;
        self.preview = None;
        self.filter.clear();
    }

    fn select_current(&mut self, current_session: &str) -> bool {
        let rows = self.visible_rows(current_session);
        if let Some(pos) = rows.iter().position(|r| {
            matches!(
                r,
                SidebarRow::Tab {
                    is_current: true,
                    ..
                }
            )
        }) {
            self.selected_idx = pos;
            true
        } else {
            self.selected_idx = 0;
            false
        }
    }

    /// The filter, read: `host:rest` keeps to that host's rows.
    fn filter(&self) -> Filter<'_> {
        let text = self.filter.trim();
        let hosts = self
            .overview
            .iter()
            .filter_map(|srv| Some((srv.server, srv.host.as_deref()?)));
        let (scope, name) = match split_host_prefix(text, hosts) {
            Some((server, rest)) => (Some(server), rest.trim()),
            None => (None, text),
        };
        Filter {
            scope,
            name,
            needle: name.to_ascii_lowercase(),
        }
    }

    /// The rows, server by server: a host with nothing to show is one row saying why; a session
    /// row heads its tabs. In the switcher a filter also ends the list with a row per connected
    /// server that creates a session of that name there, the shown server's first; a server
    /// that has a session of that name already gets none. `current_session` is a session of
    /// [`Self::shown`].
    pub fn visible_rows(&self, current_session: &str) -> Vec<SidebarRow> {
        let filter = self.filter();
        let needle = filter.needle.as_str();
        let mut rows = Vec::new();
        for srv in self.overview.iter().filter(|srv| filter.admits(srv)) {
            if let Some(status) = srv.host_row_status() {
                if filter.shows_host_row(srv) {
                    rows.push(SidebarRow::Host {
                        server: srv.server,
                        host: srv.host.clone().unwrap_or_default(),
                        status,
                    });
                }
                continue;
            }
            let host_matches = filter.matches_all_of(srv);
            for s in &srv.sessions {
                let is_cur_sess = srv.server == self.shown && s.name == current_session;
                let sess_matches =
                    needle.is_empty() || host_matches || contains_ascii_icase(&s.name, needle);
                let mut matching_tabs = Vec::new();
                for t in &s.tabs {
                    if tab_matches_filter(t, sess_matches, needle) {
                        matching_tabs.push(SidebarRow::Tab {
                            server: srv.server,
                            session_name: s.name.clone(),
                            tab_id: t.id,
                            tab_index: t.index,
                            name: t.name.clone(),
                            pane_count: t.panes.len(),
                            active_in_session: t.active,
                            is_current: is_cur_sess && t.active,
                            agent: t.agent.clone(),
                            process: tab_process(t).map(str::to_string),
                            waiting_pane: tab_waiting_pane(t),
                        });
                    }
                }
                if sess_matches || !matching_tabs.is_empty() {
                    rows.push(SidebarRow::Session {
                        server: srv.server,
                        host: srv.host.clone(),
                        name: s.name.clone(),
                        active: is_cur_sess,
                        tab_count: s.tabs.len(),
                        attached_clients: s.attached_clients,
                    });
                    rows.extend(matching_tabs);
                }
            }
        }
        if self.switcher_open() && !filter.name.is_empty() {
            let (shown, others): (Vec<_>, Vec<_>) = self
                .overview
                .iter()
                .partition(|srv| srv.server == self.shown);
            rows.extend(
                shown
                    .into_iter()
                    .chain(others)
                    .filter(|srv| {
                        filter.admits(srv)
                            && srv.status.is_none()
                            && !srv.sessions.iter().any(|s| s.name == filter.name)
                    })
                    .map(|srv| SidebarRow::NewSession {
                        server: srv.server,
                        label: srv.label.clone(),
                        name: filter.name.to_string(),
                    }),
            );
        }
        rows
    }

    /// Count panes currently in `Working`, `Waiting`, `Done`, or `Error` states across all sessions.
    pub fn agent_summary_counts(&self) -> (usize, usize, usize, usize) {
        let (mut working, mut waiting, mut done, mut error) = (0, 0, 0, 0);
        let mut count_agent = |agent: Option<&WireAgentStatus>| {
            if let Some(st) = agent {
                match st.state {
                    WireAgentState::Working => working += 1,
                    WireAgentState::Waiting => waiting += 1,
                    WireAgentState::Done => done += 1,
                    WireAgentState::Error => error += 1,
                    WireAgentState::Idle => {}
                }
            }
        };
        for (_, s) in self.sessions() {
            for t in &s.tabs {
                for p in &t.panes {
                    count_agent(p.agent.as_ref());
                }
            }
            if let Some(ref fl) = s.floating {
                count_agent(fl.agent.as_ref());
            }
        }
        (working, waiting, done, error)
    }

    pub fn handle_key(
        &mut self,
        key: Key,
        utf8: Option<&str>,
        mods: &InputMods,
        current_session: &str,
    ) -> SidebarCommand {
        let rows = self.visible_rows(current_session);
        let len = rows.len();

        // Modal Session/Workspace Switcher (`Ctrl+b w` / `Ctrl+Shift+S`).
        if self.switcher_open() {
            match key {
                Key::Escape => {
                    self.focus_pane();
                    return SidebarCommand::CloseSwitcher;
                }
                Key::ArrowDown => {
                    if len > 0 {
                        self.selected_idx = (self.selected_idx + 1) % len;
                        self.pending_select_current = false;
                    }
                    return SidebarCommand::Redraw;
                }
                Key::ArrowUp => {
                    if len > 0 {
                        self.selected_idx = (self.selected_idx + len - 1) % len;
                        self.pending_select_current = false;
                    }
                    return SidebarCommand::Redraw;
                }
                Key::KeyN | Key::KeyJ if mods.ctrl => {
                    if len > 0 {
                        self.selected_idx = (self.selected_idx + 1) % len;
                        self.pending_select_current = false;
                    }
                    return SidebarCommand::Redraw;
                }
                Key::KeyP | Key::KeyK if mods.ctrl => {
                    if len > 0 {
                        self.selected_idx = (self.selected_idx + len - 1) % len;
                        self.pending_select_current = false;
                    }
                    return SidebarCommand::Redraw;
                }
                Key::Enter | Key::NumpadEnter => {
                    if let Some(row) = rows.get(self.selected_idx) {
                        let target = row.target();
                        self.focus_pane();
                        return SidebarCommand::SelectTarget(target);
                    }
                    self.focus_pane();
                    return SidebarCommand::CloseSwitcher;
                }
                Key::Backspace => {
                    self.filter.pop();
                    self.selected_idx = 0;
                    self.pending_select_current = false;
                    return SidebarCommand::Redraw;
                }
                _ => {
                    if !mods.ctrl
                        && !mods.alt
                        && !mods.logo
                        && let Some(s) = utf8
                    {
                        for ch in s.chars() {
                            if !ch.is_control() && self.filter.chars().count() < 40 {
                                self.filter.push(ch);
                            }
                        }
                        self.selected_idx = 0;
                        self.pending_select_current = false;
                        return SidebarCommand::Redraw;
                    }
                    return SidebarCommand::None;
                }
            }
        }

        // Docked Sidebar keyboard navigation mode.
        if self.filtering {
            match key {
                Key::Escape => {
                    self.filtering = false;
                    self.filter.clear();
                    self.selected_idx = 0;
                    self.pending_select_current = false;
                    return SidebarCommand::Redraw;
                }
                Key::Enter | Key::NumpadEnter => {
                    self.filtering = false;
                    return SidebarCommand::Redraw;
                }
                Key::Backspace => {
                    self.filter.pop();
                    self.selected_idx = 0;
                    self.pending_select_current = false;
                    return SidebarCommand::Redraw;
                }
                _ => {
                    if !mods.ctrl
                        && !mods.alt
                        && !mods.logo
                        && let Some(s) = utf8
                    {
                        for ch in s.chars() {
                            if !ch.is_control() && self.filter.chars().count() < 32 {
                                self.filter.push(ch);
                            }
                        }
                        self.selected_idx = 0;
                        self.pending_select_current = false;
                        return SidebarCommand::Redraw;
                    }
                    return SidebarCommand::None;
                }
            }
        }

        let no_mods = !mods.ctrl && !mods.alt && !mods.logo && !mods.shift;
        let waiting_target = self.selected_waiting_target(current_session);
        if let Some((server, pane, state_since_ms)) = self.replying {
            if key == Key::Escape {
                self.replying = None;
                return SidebarCommand::Redraw;
            }
            if crate::keys::is_modifier_key(key) {
                return SidebarCommand::None;
            }
            return SidebarCommand::ReplyKey {
                server,
                pane,
                state_since_ms,
            };
        }
        if let Some((server, pane, state_since_ms)) = waiting_target
            && no_mods
        {
            match key {
                Key::Digit1
                | Key::Digit2
                | Key::Digit3
                | Key::Digit4
                | Key::Digit5
                | Key::Digit6
                | Key::Digit7
                | Key::Digit8
                | Key::Digit9
                | Key::KeyY => {
                    return SidebarCommand::ReplyKey {
                        server,
                        pane,
                        state_since_ms,
                    };
                }
                Key::KeyR => {
                    self.replying = Some((server, pane, state_since_ms));
                    return SidebarCommand::Redraw;
                }
                _ => {}
            }
        }

        if !mods.ctrl && !mods.alt && !mods.logo && utf8 == Some("/") {
            self.filtering = true;
            self.filter.clear();
            self.selected_idx = 0;
            self.pending_select_current = false;
            return SidebarCommand::Redraw;
        }

        match key {
            Key::Escape if !mods.ctrl && !mods.alt && !mods.logo => {
                self.focus_pane();
                SidebarCommand::Unfocus
            }
            Key::KeyQ | Key::KeyH | Key::ArrowLeft if no_mods => {
                self.focus_pane();
                SidebarCommand::Unfocus
            }
            Key::KeyB if no_mods => {
                self.focus_pane();
                SidebarCommand::ToggleDock
            }
            Key::KeyJ | Key::ArrowDown if no_mods => {
                if len > 0 {
                    self.selected_idx = (self.selected_idx + 1) % len;
                    self.pending_select_current = false;
                }
                SidebarCommand::Redraw
            }
            Key::KeyK | Key::ArrowUp if no_mods => {
                if len > 0 {
                    self.selected_idx = (self.selected_idx + len - 1) % len;
                    self.pending_select_current = false;
                }
                SidebarCommand::Redraw
            }
            Key::Tab if no_mods => {
                // Jump to next tab with a non-idle agent status (Waiting/Error/Done/Working).
                if len > 0 {
                    for offset in 1..=len {
                        let idx = (self.selected_idx + offset) % len;
                        if matches!(
                            rows[idx],
                            SidebarRow::Tab {
                                agent: Some(ref st),
                                ..
                            } if st.state != WireAgentState::Idle
                        ) {
                            self.selected_idx = idx;
                            self.pending_select_current = false;
                            break;
                        }
                    }
                }
                SidebarCommand::Redraw
            }
            Key::Slash if no_mods => {
                self.filtering = true;
                self.filter.clear();
                self.selected_idx = 0;
                self.pending_select_current = false;
                SidebarCommand::Redraw
            }
            Key::Enter | Key::NumpadEnter | Key::Space | Key::KeyL | Key::ArrowRight if no_mods => {
                if let Some(row) = rows.get(self.selected_idx) {
                    let target = row.target();
                    self.focus_pane();
                    SidebarCommand::SelectTarget(target)
                } else {
                    self.focus_pane();
                    SidebarCommand::Unfocus
                }
            }
            Key::KeyN if no_mods => match rows.get(self.selected_idx) {
                Some(row) => match row.session_name() {
                    Some(session) => SidebarCommand::NewTab {
                        server: row.server(),
                        session: session.to_string(),
                    },
                    None => SidebarCommand::None,
                },
                None => SidebarCommand::NewTab {
                    server: self.shown,
                    session: current_session.to_string(),
                },
            },
            Key::KeyM if mods.shift && !mods.ctrl && !mods.alt && !mods.logo => {
                SidebarCommand::MergeWorktree
            }
            Key::KeyX if no_mods => SidebarCommand::CloseRow,
            _ => SidebarCommand::None,
        }
    }
}

fn same_row_identity(a: &SidebarTarget, b: &SidebarTarget) -> bool {
    match (a, b) {
        (SidebarTarget::Host { server: a }, SidebarTarget::Host { server: b }) => a == b,
        (
            SidebarTarget::Session {
                server: sa,
                name: a,
            },
            SidebarTarget::Session {
                server: sb,
                name: b,
            },
        ) => sa == sb && a == b,
        (
            SidebarTarget::Tab {
                server: sa,
                tab_id: a,
                ..
            },
            SidebarTarget::Tab {
                server: sb,
                tab_id: b,
                ..
            },
        ) => sa == sb && a == b,
        (
            SidebarTarget::NewSession {
                server: sa,
                name: a,
            },
            SidebarTarget::NewSession {
                server: sb,
                name: b,
            },
        ) => sa == sb && a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{PaneOverview, SessionId};

    fn sample_overview() -> Vec<SessionOverview> {
        vec![
            SessionOverview {
                id: SessionId(1),
                name: "iskra".to_string(),
                cwd: None,
                active_tab: TabId(1),
                focused_pane: PaneId(1),
                cols: 120,
                rows: 40,
                attached_clients: 1,
                hidden: false,
                last_used: false,
                tabs: vec![
                    TabOverview {
                        id: TabId(1),
                        index: 1,
                        name: "main".to_string(),
                        active: true,
                        zoomed: false,
                        active_pane: PaneId(1),
                        agent: None,
                        panes: vec![PaneOverview {
                            id: PaneId(1),
                            title: "nvim".to_string(),
                            cwd: Some("/work/iskra".to_string()),
                            process: Some("nvim".to_string()),
                            focused: true,
                            floating: false,
                            agent: None,
                            statuses: Vec::new(),
                            agent_session: None,
                            state_keys: Vec::new(),
                            rpc_methods: Vec::new(),
                        }],
                    },
                    TabOverview {
                        id: TabId(2),
                        index: 2,
                        name: "auth-wt".to_string(),
                        active: false,
                        zoomed: false,
                        active_pane: PaneId(2),
                        agent: Some(WireAgentStatus::simple(
                            WireAgentState::Waiting,
                            "approve edit",
                            100,
                        )),
                        panes: vec![PaneOverview {
                            id: PaneId(2),
                            title: "claude".to_string(),
                            cwd: Some("/work/iskra__worktrees/auth-wt".to_string()),
                            process: Some("claude".to_string()),
                            focused: false,
                            floating: false,
                            agent: Some(WireAgentStatus::simple(
                                WireAgentState::Waiting,
                                "approve edit",
                                100,
                            )),
                            statuses: vec![WireAgentStatus::simple(
                                WireAgentState::Waiting,
                                "approve edit",
                                100,
                            )],
                            agent_session: None,
                            state_keys: Vec::new(),
                            rpc_methods: Vec::new(),
                        }],
                    },
                ],
                floating: None,
            },
            SessionOverview {
                id: SessionId(2),
                name: "backend".to_string(),
                cwd: None,
                active_tab: TabId(3),
                focused_pane: PaneId(3),
                cols: 120,
                rows: 40,
                attached_clients: 0,
                hidden: false,
                last_used: false,
                tabs: vec![TabOverview {
                    id: TabId(3),
                    index: 1,
                    name: "api".to_string(),
                    active: true,
                    zoomed: false,
                    active_pane: PaneId(3),
                    agent: Some(WireAgentStatus::simple(
                        WireAgentState::Done,
                        "tests green",
                        200,
                    )),
                    panes: vec![PaneOverview {
                        id: PaneId(3),
                        title: "codex".to_string(),
                        cwd: Some("/work/backend".to_string()),
                        process: Some("codex".to_string()),
                        focused: true,
                        floating: false,
                        agent: Some(WireAgentStatus::simple(
                            WireAgentState::Done,
                            "tests green",
                            200,
                        )),
                        statuses: vec![WireAgentStatus::simple(
                            WireAgentState::Done,
                            "tests green",
                            200,
                        )],
                        agent_session: None,
                        state_keys: Vec::new(),
                        rpc_methods: Vec::new(),
                    }],
                }],
                floating: None,
            },
        ]
    }

    #[test]
    fn filters_rows_and_jumps_between_agent_tabs() {
        let mut sb = SidebarState::new(true, 28);
        sb.set_overview(ServerSessions::home(sample_overview()), "iskra");
        sb.focus_dock("iskra");
        assert_eq!(sb.visible_rows("iskra").len(), 5);
        assert_eq!(sb.agent_summary_counts(), (0, 1, 1, 0));

        // Tab jumps to `auth-wt` (Waiting).
        let mods = InputMods::default();
        assert_eq!(
            sb.handle_key(Key::Tab, None, &mods, "iskra"),
            SidebarCommand::Redraw
        );
        assert_eq!(
            sb.visible_rows("iskra")[sb.selected_idx].target(),
            SidebarTarget::Tab {
                server: ServerId::HOME,
                session_name: "iskra".to_string(),
                tab_id: TabId(2),
                tab_index: 2,
            }
        );

        // A switcher filter nothing matches offers to create that session, and Enter does.
        sb.open_switcher("iskra");
        sb.handle_key(Key::KeyA, Some("brand-new"), &mods, "iskra");
        assert_eq!(
            sb.visible_rows("iskra"),
            vec![SidebarRow::NewSession {
                server: ServerId::HOME,
                label: "this machine".to_string(),
                name: "brand-new".to_string(),
            }]
        );
        assert_eq!(
            sb.handle_key(Key::Enter, None, &mods, "iskra"),
            SidebarCommand::SelectTarget(SidebarTarget::NewSession {
                server: ServerId::HOME,
                name: "brand-new".to_string(),
            })
        );
    }

    /// The switcher ends a filtered list with a row per connected server that creates the
    /// session there, the shown server's first; `host:` keeps to one host.
    #[test]
    fn switcher_offers_a_new_session_on_each_connected_host() {
        let remote = ServerId(1);
        let down = ServerId(2);
        let mut overview = ServerSessions::home(sample_overview());
        overview.push(ServerSessions {
            server: remote,
            host: Some("box".to_string()),
            label: "box".to_string(),
            status: None,
            sessions: sample_overview()[1..].to_vec(),
        });
        overview.push(ServerSessions {
            server: down,
            host: Some("gpu".to_string()),
            label: "gpu".to_string(),
            status: Some("ssh failed".to_string()),
            sessions: Vec::new(),
        });
        let mut sb = SidebarState::new(true, 28);
        sb.set_overview(overview, "iskra");
        sb.shown = remote;
        let mods = InputMods::default();
        let new_on = |sb: &SidebarState| -> Vec<(ServerId, String)> {
            sb.visible_rows("iskra")
                .into_iter()
                .filter_map(|r| match r {
                    SidebarRow::NewSession { server, name, .. } => Some((server, name)),
                    _ => None,
                })
                .collect()
        };
        let type_filter = |sb: &mut SidebarState, text: &str| {
            sb.open_switcher("iskra");
            sb.handle_key(Key::KeyA, Some(text), &mods, "iskra");
        };

        // Matching rows first, then a row per connected host, the shown one first.
        type_filter(&mut sb, "back");
        let rows = sb.visible_rows("iskra");
        assert!(
            matches!(
                rows[0],
                SidebarRow::Session {
                    server: ServerId::HOME,
                    ..
                }
            ),
            "{rows:#?}"
        );
        assert_eq!(
            new_on(&sb),
            vec![
                (remote, "back".to_string()),
                (ServerId::HOME, "back".to_string())
            ]
        );

        // A host that has the session already is not offered it; Enter goes to the match.
        type_filter(&mut sb, "backend");
        assert_eq!(new_on(&sb), Vec::new());
        assert!(matches!(
            sb.handle_key(Key::Enter, None, &mods, "iskra"),
            SidebarCommand::SelectTarget(SidebarTarget::Session { .. })
        ));

        // `host:` (any case) keeps to that host's rows and offers it alone.
        type_filter(&mut sb, "BOX:back");
        let rows = sb.visible_rows("iskra");
        assert!(rows.iter().all(|r| r.server() == remote), "{rows:#?}");
        assert_eq!(new_on(&sb), vec![(remote, "back".to_string())]);
        type_filter(&mut sb, "box: fresh");
        assert_eq!(
            sb.visible_rows("iskra"),
            vec![SidebarRow::NewSession {
                server: remote,
                label: "box".to_string(),
                name: "fresh".to_string(),
            }]
        );
        type_filter(&mut sb, "box:");
        assert_eq!(sb.visible_rows("iskra").len(), 2, "box's session and tab");
        assert_eq!(new_on(&sb), Vec::new());

        // A host that is not connected says why and offers nothing.
        type_filter(&mut sb, "gpu:x");
        assert!(matches!(
            sb.visible_rows("iskra")[..],
            [SidebarRow::Host { server, .. }] if server == down
        ));

        // A prefix that names no host is part of the name.
        type_filter(&mut sb, "nohost:x");
        assert_eq!(
            new_on(&sb),
            vec![
                (remote, "nohost:x".to_string()),
                (ServerId::HOME, "nohost:x".to_string())
            ]
        );

        // The docked sidebar's filter never offers to create.
        sb.focus_dock("iskra");
        sb.filter = "fresh".to_string();
        assert!(sb.visible_rows("iskra").is_empty());
    }

    #[test]
    fn digits_reply_to_selected_waiting_agent_and_r_enters_reply_mode() {
        let mut sb = SidebarState::new(true, 28);
        sb.set_overview(ServerSessions::home(sample_overview()), "iskra");
        sb.focus_dock("iskra");
        let mods = InputMods::default();

        // On the idle `main` tab, digits do nothing and there is no reply target.
        assert_eq!(sb.selected_waiting_pane("iskra"), None);
        assert_eq!(
            sb.handle_key(Key::Digit1, Some("1"), &mods, "iskra"),
            SidebarCommand::None
        );

        sb.handle_key(Key::Tab, None, &mods, "iskra");
        assert_eq!(
            sb.selected_waiting_pane("iskra"),
            Some((ServerId::HOME, PaneId(2)))
        );
        assert_eq!(
            sb.handle_key(Key::Digit2, Some("2"), &mods, "iskra"),
            SidebarCommand::ReplyKey {
                server: ServerId::HOME,
                pane: PaneId(2),
                state_since_ms: 100,
            }
        );

        // `r` forwards every key (including `j`, normally navigation) until Escape.
        sb.handle_key(Key::KeyR, Some("r"), &mods, "iskra");
        assert_eq!(sb.replying, Some((ServerId::HOME, PaneId(2), 100)));
        assert_eq!(
            sb.handle_key(Key::KeyJ, Some("j"), &mods, "iskra"),
            SidebarCommand::ReplyKey {
                server: ServerId::HOME,
                pane: PaneId(2),
                state_since_ms: 100,
            }
        );
        assert_eq!(
            sb.handle_key(Key::Escape, None, &mods, "iskra"),
            SidebarCommand::Redraw
        );
        assert_eq!(sb.replying, None);
        assert!(sb.dock_focused(), "Escape leaves reply mode, not the dock");

        // A newer prompt (`state_since_ms` changed) also exits reply mode so keystrokes don't
        // bleed into a different prompt.
        sb.handle_key(Key::KeyR, Some("r"), &mods, "iskra");
        assert_eq!(sb.replying, Some((ServerId::HOME, PaneId(2), 100)));
        let mut newer = sample_overview();
        newer[0].tabs[1].agent.as_mut().unwrap().state_since_ms = 200;
        newer[0].tabs[1].panes[0]
            .agent
            .as_mut()
            .unwrap()
            .state_since_ms = 200;
        sb.set_overview(ServerSessions::home(newer), "iskra");
        assert_eq!(sb.replying, None);

        // Once the agent stops waiting, reply mode ends on the next overview push.
        sb.handle_key(Key::KeyR, Some("r"), &mods, "iskra");
        let mut ov = sample_overview();
        ov[0].tabs[1].agent = None;
        ov[0].tabs[1].panes[0].agent = None;
        sb.set_overview(ServerSessions::home(ov), "iskra");
        assert_eq!(sb.replying, None);
    }

    /// Two servers with sessions of the same names: each row keeps its server, only the shown
    /// server's session is current, and a host with nothing to show is one row saying why.
    #[test]
    fn rows_of_several_servers_keep_their_server() {
        let remote = ServerId(1);
        let down = ServerId(2);
        let mut overview = ServerSessions::home(sample_overview());
        overview.push(ServerSessions {
            server: remote,
            host: Some("box".to_string()),
            label: "box".to_string(),
            status: None,
            sessions: sample_overview(),
        });
        overview.push(ServerSessions {
            server: down,
            host: Some("gpu".to_string()),
            label: "gpu".to_string(),
            status: Some("ssh failed".to_string()),
            sessions: Vec::new(),
        });
        let mut sb = SidebarState::new(true, 28);
        sb.set_overview(overview, "iskra");
        let current = |sb: &SidebarState| -> Vec<ServerId> {
            sb.visible_rows("iskra")
                .iter()
                .filter_map(|r| match r {
                    SidebarRow::Tab {
                        is_current: true,
                        server,
                        ..
                    } => Some(*server),
                    _ => None,
                })
                .collect()
        };
        let rows = sb.visible_rows("iskra");
        assert_eq!(rows.len(), 11, "{rows:#?}");
        assert_eq!(current(&sb), vec![ServerId::HOME]);
        assert!(
            matches!(&rows[5], SidebarRow::Session { server, host: Some(h), name, .. }
                if *server == remote && h == "box" && name == "iskra"),
            "{:?}",
            rows[5]
        );
        assert_eq!(
            rows[10],
            SidebarRow::Host {
                server: down,
                host: "gpu".to_string(),
                status: "ssh failed".to_string(),
            }
        );
        assert_eq!(sb.agent_summary_counts(), (0, 2, 2, 0));

        sb.shown = remote;
        assert_eq!(current(&sb), vec![remote]);

        // The waiting agent under the cursor is the one of the row's server.
        sb.focus_dock("iskra");
        for filter in [
            "", "box", "gpu", "auth", "nope", "box:auth", "box:", "gpu:x",
        ] {
            sb.filter = filter.to_string();
            let rows = sb.visible_rows("iskra");
            if filter == "box" {
                assert!(rows.iter().all(|r| r.server() == remote), "{rows:#?}");
                assert_eq!(rows.len(), 5);
            }
            for idx in 0..=rows.len() {
                sb.selected_idx = idx;
                let expected = match rows.get(idx) {
                    Some(SidebarRow::Tab {
                        server,
                        waiting_pane,
                        ..
                    }) => waiting_pane.map(|p| (*server, p)),
                    _ => None,
                };
                assert_eq!(
                    sb.selected_waiting_pane("iskra"),
                    expected,
                    "mismatch for filter={filter:?} idx={idx}"
                );
            }
        }
    }

    #[test]
    fn elapsed_labels_and_preview_trimming() {
        assert_eq!(format_elapsed(10_000, 1_000), "9s");
        assert_eq!(format_elapsed(5 * 60_000, 0), "5m");
        assert_eq!(format_elapsed(2 * 3_600_000 + 5 * 60_000, 0), "2h05m");
        assert_eq!(format_elapsed(3 * 86_400_000, 0), "3d");
        assert_eq!(format_elapsed(0, 5_000), "0s");
        let mut st = WireAgentStatus::simple(WireAgentState::Working, "", 60_000);
        assert_eq!(
            (
                agent_status_glyph(&st),
                agent_status_elapsed(120_000, &st).as_str()
            ),
            ("●", "1m")
        );
        st.quiet_since_ms = Some(60_000);
        assert_eq!(
            (
                agent_status_glyph(&st),
                agent_status_elapsed(780_000, &st).as_str()
            ),
            ("◌", "stalled 12m")
        );

        let screen = "old\n╭────╮\n│ Allow edit? │\n│ ❯ 1. Yes    │\n│   2. No     │\n╰────╯\n\n\n";
        assert_eq!(
            preview_lines(screen),
            vec!["old", "Allow edit?", "❯ 1. Yes", "2. No"]
        );
    }

    #[test]
    fn selected_waiting_pane_matches_visible_rows_unfiltered_and_filtered() {
        let mut sb = SidebarState::new(true, 28);
        sb.set_overview(ServerSessions::home(sample_overview()), "iskra");
        sb.focus_dock("iskra");

        for filter in ["", "AUTH", "waiting", "ops", "nope"] {
            sb.filter = filter.to_string();
            let rows = sb.visible_rows("iskra");
            for idx in 0..=rows.len() {
                sb.selected_idx = idx;
                let expected = match rows.get(idx) {
                    Some(SidebarRow::Tab {
                        server,
                        waiting_pane,
                        ..
                    }) => waiting_pane.map(|p| (*server, p)),
                    _ => None,
                };
                assert_eq!(
                    sb.selected_waiting_pane("iskra"),
                    expected,
                    "mismatch for filter={filter:?} idx={idx}"
                );
            }
        }
    }

    #[test]
    fn opening_closed_sidebar_selects_active_tab_on_overview_and_preserves_target_across_updates() {
        let mut sb = SidebarState::new(false, 28);
        // Opened before any overview arrives (as happens when `overview_subscribed` was false).
        sb.focus_dock("iskra");
        assert_eq!(sb.selected_idx, 0);

        // First overview lands on the current tab (`TabId(1)`), not row 0 (the session header).
        let ov = sample_overview();
        sb.set_overview(ServerSessions::home(ov.clone()), "iskra");
        assert!(matches!(
            sb.selected_row("iskra"),
            Some(SidebarRow::Tab {
                tab_id: TabId(1),
                is_current: true,
                ..
            })
        ));

        // Move down to `TabId(2)`, then remove `TabId(1)` above it: selection stays on `TabId(2)`.
        let plain = InputMods::default();
        sb.handle_key(Key::KeyJ, Some("j"), &plain, "iskra");
        assert!(matches!(
            sb.selected_row("iskra"),
            Some(SidebarRow::Tab {
                tab_id: TabId(2),
                ..
            })
        ));
        let mut shrunk = ov;
        shrunk[0].tabs.remove(0);
        sb.set_overview(ServerSessions::home(shrunk), "iskra");
        assert!(matches!(
            sb.selected_row("iskra"),
            Some(SidebarRow::Tab {
                tab_id: TabId(2),
                ..
            })
        ));
    }

    #[test]
    fn docked_sidebar_rejects_modified_chords_for_plain_actions() {
        let mut sb = SidebarState::new(true, 28);
        sb.set_overview(ServerSessions::home(sample_overview()), "iskra");
        sb.focus_dock("iskra");
        let plain = InputMods::default();
        // Move to waiting tab (`TabId(2)`).
        sb.handle_key(Key::KeyJ, Some("j"), &plain, "iskra");
        assert_eq!(
            sb.selected_waiting_pane("iskra"),
            Some((ServerId::HOME, PaneId(2)))
        );

        let shift = InputMods {
            shift: true,
            ..Default::default()
        };
        let ctrl = InputMods {
            ctrl: true,
            ..Default::default()
        };
        let alt = InputMods {
            alt: true,
            ..Default::default()
        };
        let logo = InputMods {
            logo: true,
            ..Default::default()
        };

        for m in [&shift, &ctrl, &alt, &logo] {
            assert_eq!(
                sb.handle_key(Key::KeyX, None, m, "iskra"),
                SidebarCommand::None
            );
            assert_eq!(
                sb.handle_key(Key::KeyB, None, m, "iskra"),
                SidebarCommand::None
            );
            assert_eq!(
                sb.handle_key(Key::KeyN, None, m, "iskra"),
                SidebarCommand::None
            );
            assert_eq!(
                sb.handle_key(Key::KeyQ, None, m, "iskra"),
                SidebarCommand::None
            );
            assert_eq!(
                sb.handle_key(Key::Digit1, Some("!"), m, "iskra"),
                SidebarCommand::None
            );
            assert_eq!(
                sb.handle_key(Key::KeyY, Some("Y"), m, "iskra"),
                SidebarCommand::None
            );
            assert_eq!(
                sb.handle_key(Key::KeyR, Some("R"), m, "iskra"),
                SidebarCommand::None
            );
        }
        assert_eq!(
            sb.handle_key(Key::Slash, Some("?"), &shift, "iskra"),
            SidebarCommand::None
        );
        assert!(!sb.filtering);
        // Plain `x` still closes the row, and `Shift+M` still triggers merge.
        assert_eq!(
            sb.handle_key(Key::KeyX, Some("x"), &plain, "iskra"),
            SidebarCommand::CloseRow
        );
        assert_eq!(
            sb.handle_key(Key::KeyM, Some("M"), &shift, "iskra"),
            SidebarCommand::MergeWorktree
        );
    }
}
