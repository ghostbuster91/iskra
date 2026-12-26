//! The session, tab and pane a command acts on: the ones it names, else the ones it runs in.

use std::path::Path;

use iskra_proto::{ClientMsg, LayoutSnapshot, PaneId, ServerMsg, TabId};

use crate::{fail, fail_code, get_overview_or_fail, resolve_single_pane, rpc};

pub(crate) fn env_session() -> Option<String> {
    std::env::var("ISKRA_SESSION")
        .ok()
        .filter(|s| !s.is_empty())
}

pub(crate) fn env_tab() -> Option<TabId> {
    env_id("ISKRA_TAB").map(TabId)
}

pub(crate) fn env_pane() -> Option<PaneId> {
    env_id("ISKRA_PANE").map(PaneId)
}

fn env_id(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// The layout of `session`, or of the session the daemon falls back to.
pub(crate) fn layout_or_fail(socket: &Path, session: Option<String>) -> LayoutSnapshot {
    match rpc(socket, ClientMsg::GetLayout { session }) {
        Ok(ServerMsg::LayoutUpdate(layout)) => layout,
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected reply: {other:?}")),
        Err(e) => fail(e),
    }
}

/// The tab a command acts on when it names none: the one it runs in, which need not be the one on
/// screen, or the active tab when that is not in this session.
pub(crate) fn own_tab(layout: &LayoutSnapshot) -> TabId {
    env_tab()
        .filter(|own| layout.tabs.iter().any(|t| t.id == *own))
        .unwrap_or(layout.active_tab)
}

/// The tab called `name`, in `session` when there is one, with the name of its session.
pub(crate) fn tab_named(socket: &Path, session: Option<&str>, name: &str) -> (String, TabId) {
    get_overview_or_fail(socket)
        .iter()
        .filter(|s| session.is_none_or(|wanted| s.name == wanted))
        .find_map(|s| {
            let tab = s.tabs.iter().find(|t| t.name == name)?;
            Some((s.name.clone(), tab.id))
        })
        .unwrap_or_else(|| fail(format!("tab `{name}` not found")))
}

/// The one pane `raw` names: an id, or any target `iskra send` takes. An id is not looked up: the
/// request that uses it says when it is gone.
pub(crate) fn pane_or_fail(socket: &Path, raw: &str) -> PaneId {
    match raw.strip_prefix('%').unwrap_or(raw).parse() {
        Ok(id) => PaneId(id),
        Err(_) => live_pane_or_fail(socket, raw),
    }
}

/// [`pane_or_fail`], failing also for the id of a pane that is gone.
pub(crate) fn live_pane_or_fail(socket: &Path, raw: &str) -> PaneId {
    resolve_single_pane(&get_overview_or_fail(socket), raw)
        .unwrap_or_else(|(code, message)| fail_code(code, message))
}
