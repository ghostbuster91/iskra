//! The agent conversation a pane runs: who may report it, and how long it counts (ADR-0037).

use std::time::{Duration, Instant};

use iskra_proto::process::ProcessStat;
use iskra_proto::{WireAgentReport, WireAgentSession};

/// How long a conversation outlives its agent when that one ended without a word. At logout agents
/// end moments before the daemon, and theirs are the conversations to come back to.
const KEEP_WITHOUT_AGENT: Duration = Duration::from_secs(5);

/// The process of an agent, which has the pane's terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    pid: u32,
    started: u64,
}

impl Owner {
    /// Process `pid` as the agent of the pane whose first process is `first`. Refused unless it is
    /// the user's and has a terminal, which an agent started by another agent has not. `None` if
    /// that is another one, as in tmux: the pane cannot tell how long the agent is there.
    pub(crate) fn in_pane(pid: u32, first: u32) -> Result<Option<Self>, String> {
        let gone = || format!("process {pid} not found");
        let agent = ProcessStat::of(pid).ok_or_else(gone)?;
        if agent.terminal == 0 {
            return Err(format!("process {pid} has no terminal"));
        }
        // SAFETY: `geteuid` has no preconditions and never fails.
        let user = unsafe { libc::geteuid() };
        if effective_user(pid).ok_or_else(gone)? != user {
            return Err(format!("process {pid} runs as another user"));
        }
        let in_pane = ProcessStat::of(first).is_some_and(|f| f.terminal == agent.terminal);
        Ok(in_pane.then_some(Self {
            pid,
            started: agent.started,
        }))
    }

    fn is_alive(self) -> bool {
        ProcessStat::of(self.pid).is_some_and(|p| p.started == self.started)
    }
}

/// From `status` and not the owner of `/proc/<pid>`, which is root for a process that does not
/// want to be dumped.
fn effective_user(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let ids = status.lines().find_map(|l| l.strip_prefix("Uid:"))?;
    ids.split_ascii_whitespace().nth(1)?.parse().ok()
}

/// The conversation of one pane.
#[derive(Default)]
pub(crate) struct Conversation {
    current: Option<Current>,
    /// The one from before the daemon started, until `iskra resume` fetches it.
    restored: Option<Box<WireAgentSession>>,
}

struct Current {
    session: Box<WireAgentSession>,
    owner: Option<Owner>,
    /// When its agent was first seen to be gone.
    gone_since: Option<Instant>,
}

impl Conversation {
    pub(crate) fn restored(session: Option<WireAgentSession>) -> Self {
        Self {
            current: None,
            restored: session.map(Box::new),
        }
    }

    pub(crate) fn current(&self) -> Option<&WireAgentSession> {
        self.current.as_ref().map(|c| &*c.session)
    }

    /// Take a report from an agent, or from somebody who names none. Returns whether
    /// [`Self::current`] changed.
    pub(crate) fn report(
        &mut self,
        report: WireAgentReport,
        owner: Option<Owner>,
    ) -> Result<bool, String> {
        let agent = self.current.as_ref().and_then(|c| c.owner);
        if owner.is_none()
            && let Some(agent) = agent
            && agent.is_alive()
        {
            return Err(format!(
                "the pane's agent, process {}, reports its own conversation",
                agent.pid
            ));
        }
        match report {
            WireAgentReport::Started(session) => {
                let changed = self.current() != Some(&session);
                self.current = Some(Current {
                    session: Box::new(session),
                    owner,
                    gone_since: None,
                });
                self.restored = None;
                Ok(changed)
            }
            // A late one: the pane runs the next conversation already.
            WireAgentReport::Ended { id: Some(id) }
                if self.current().is_none_or(|current| current.id != id) =>
            {
                Ok(false)
            }
            WireAgentReport::Ended { .. } => Ok(self.current.take().is_some()),
        }
    }

    /// Forget the conversation of an agent that has been gone for a while. Returns whether there
    /// was one.
    pub(crate) fn expire(&mut self, now: Instant) -> bool {
        let Some(current) = &mut self.current else {
            return false;
        };
        if current.owner.is_none_or(Owner::is_alive) {
            return false;
        }
        let gone_since = *current.gone_since.get_or_insert(now);
        if now.duration_since(gone_since) < KEEP_WITHOUT_AGENT {
            return false;
        }
        self.current = None;
        true
    }

    /// What to resume after a restart. A conversation nobody has resumed yet counts until the
    /// pane is `used` for something else.
    pub(crate) fn to_save(&self, used: bool) -> Option<&WireAgentSession> {
        match &self.current {
            Some(current) => current.owner.map(|_| &*current.session),
            None => self.restored.as_deref().filter(|_| !used),
        }
    }

    /// The conversation from before the daemon started, once.
    pub(crate) fn take_restored(&mut self) -> Option<WireAgentSession> {
        self.restored.take().map(|session| *session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str) -> WireAgentSession {
        WireAgentSession {
            app: "claude-code".to_string(),
            id: id.to_string(),
            transcript: None,
            cwd: None,
        }
    }

    fn started(id: &str) -> WireAgentReport {
        WireAgentReport::Started(session(id))
    }

    fn ended(id: &str) -> WireAgentReport {
        WireAgentReport::Ended {
            id: Some(id.to_string()),
        }
    }

    fn id(conversation: Option<&WireAgentSession>) -> Option<&str> {
        conversation.map(|s| s.id.as_str())
    }

    fn this_process() -> Owner {
        let pid = std::process::id();
        let started = ProcessStat::of(pid).expect("this process").started;
        Owner { pid, started }
    }

    #[test]
    fn only_the_agent_itself_changes_the_conversation_while_it_runs() {
        let agent = Some(this_process());
        let mut c = Conversation::default();
        assert_eq!(c.report(started("a"), agent), Ok(true));
        assert!(c.report(started("nested"), None).is_err());
        assert!(c.report(WireAgentReport::Ended { id: None }, None).is_err());
        assert_eq!(id(c.current()), Some("a"));

        // `/clear` starts the next conversation; the end of the last one comes late.
        assert_eq!(c.report(started("b"), agent), Ok(true));
        assert_eq!(c.report(ended("a"), agent), Ok(false));
        assert_eq!(id(c.to_save(true)), Some("b"));
        assert_eq!(c.report(ended("b"), agent), Ok(true));
        assert_eq!(id(c.current()), None);

        // One that names no process is shown, and not saved.
        assert_eq!(c.report(started("c"), None), Ok(true));
        assert_eq!(id(c.current()), Some("c"));
        assert_eq!(id(c.to_save(false)), None);
    }

    #[test]
    fn the_conversation_of_an_agent_that_is_gone_is_kept_for_a_while() {
        // The same pid, started at another time: this process has reused it.
        let agent = Some(Owner {
            started: 0,
            ..this_process()
        });
        let mut c = Conversation::default();
        assert_eq!(c.report(started("a"), agent), Ok(true));
        let noticed = Instant::now();
        // However often it is looked at meanwhile.
        for _ in 0..3 {
            assert!(!c.expire(noticed));
        }
        assert!(!c.expire(noticed + Duration::from_millis(4900)));
        assert_eq!(id(c.to_save(true)), Some("a"));
        assert!(c.expire(noticed + Duration::from_secs(5)));
        assert_eq!(id(c.current()), None);

        assert_eq!(c.report(started("b"), Some(this_process())), Ok(true));
        assert!(!c.expire(noticed));
        assert!(!c.expire(noticed + Duration::from_secs(60)));
    }

    #[test]
    fn a_restored_conversation_waits_until_it_is_fetched_or_the_pane_is_used() {
        let mut c = Conversation::restored(Some(session("a")));
        assert_eq!(id(c.current()), None);
        assert_eq!(id(c.to_save(false)), Some("a"));
        assert_eq!(id(c.to_save(true)), None);
        assert_eq!(c.take_restored(), Some(session("a")));
        assert_eq!(c.take_restored(), None);

        let mut c = Conversation::restored(Some(session("a")));
        assert_eq!(c.report(started("b"), None), Ok(true));
        assert_eq!(c.take_restored(), None);
    }
}
