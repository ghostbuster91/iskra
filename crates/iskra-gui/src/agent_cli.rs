//! GUI triggers for agent interop (Slice 8F): fork, fork into a worktree, cross-review and
//! hand off the focused pane's agent.
//!
//! The GUI does no git or transcript IO. Each action runs the `iskra` CLI with the GUI's socket,
//! on a short-lived thread that waits for it, and reports the outcome back to the event loop so
//! failures show up as a toast. Questions (branch name, handoff target) are asked by the CLI
//! itself through the `iskra input` / `iskra pick` UI prompts (`--ask`).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use iskra_proto::PaneId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCliKind {
    Fork,
    ForkWorktree,
    Review,
    Handoff,
    /// Ask the worktree's agent to commit, rebase and merge (`iskra wt finish` → `/iskra:merge`).
    FinishWorktree,
}

impl AgentCliKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Fork => "Fork",
            Self::ForkWorktree => "Fork into worktree",
            Self::Review => "Review",
            Self::Handoff => "Hand off",
            Self::FinishWorktree => "Merge worktree",
        }
    }

    /// CLI arguments acting on `pane`.
    pub fn args(self, pane: PaneId) -> Vec<String> {
        let p = format!("%{}", pane.0);
        let v: &[&str] = match self {
            Self::Fork => &["fork", &p],
            Self::ForkWorktree => &["fork", &p, "--wt", "--ask"],
            Self::Review => &["review", &p],
            Self::Handoff => &["handoff", &p, "--ask"],
            Self::FinishWorktree => &["wt", "finish", "--pane", &p],
        };
        v.iter().map(|s| s.to_string()).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCliOutcome {
    /// First line of the CLI's stdout.
    Done(String),
    /// The user dismissed an `--ask` prompt (exit 130): nothing to report.
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCliDone {
    pub kind: AgentCliKind,
    pub outcome: AgentCliOutcome,
}

/// Exit code the CLI uses for a cancelled `--ask` prompt.
const EXIT_CANCELLED: i32 = 130;

pub fn classify(code: Option<i32>, stdout: &str, stderr: &str) -> AgentCliOutcome {
    match code {
        Some(0) => AgentCliOutcome::Done(stdout.lines().next().unwrap_or("").trim().to_string()),
        Some(EXIT_CANCELLED) => AgentCliOutcome::Cancelled,
        _ => {
            let msg = stderr
                .lines()
                .map(|l| l.trim().trim_start_matches("error:").trim())
                .find(|l| !l.is_empty())
                .unwrap_or("the iskra CLI failed")
                .to_string();
            AgentCliOutcome::Failed(msg)
        }
    }
}

/// Maximum concurrent background `iskra` CLI runs launched from GUI keybindings.
const MAX_CONCURRENT_AGENT_CLI: usize = 4;
static ACTIVE_AGENT_CLI: AtomicUsize = AtomicUsize::new(0);

struct ActiveSlot;

impl ActiveSlot {
    fn try_acquire() -> Option<Self> {
        let mut cur = ACTIVE_AGENT_CLI.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_CONCURRENT_AGENT_CLI {
                return None;
            }
            match ACTIVE_AGENT_CLI.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for ActiveSlot {
    fn drop(&mut self) {
        ACTIVE_AGENT_CLI.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Run `cli <kind args>` against `socket` in the background; `done` is called from the waiting
/// thread with the outcome. Capped at [`MAX_CONCURRENT_AGENT_CLI`] concurrent runs.
pub fn spawn(
    cli: PathBuf,
    socket: PathBuf,
    kind: AgentCliKind,
    pane: PaneId,
    done: impl FnOnce(AgentCliDone) + Send + 'static,
) {
    let Some(slot) = ActiveSlot::try_acquire() else {
        done(AgentCliDone {
            kind,
            outcome: AgentCliOutcome::Failed("too many agent commands already running".to_string()),
        });
        return;
    };
    let args = kind.args(pane);
    let spawned = std::thread::Builder::new()
        .name("iskra-agent-cli".to_string())
        .spawn(move || {
            let _slot = slot;
            let outcome = match Command::new(&cli)
                .args(&args)
                .env("ISKRA_SOCKET", &socket)
                .env_remove("ISKRA_PANE")
                .stdin(Stdio::null())
                .output()
            {
                Ok(out) => classify(
                    out.status.code(),
                    &String::from_utf8_lossy(&out.stdout),
                    &String::from_utf8_lossy(&out.stderr),
                ),
                Err(e) => AgentCliOutcome::Failed(format!("cannot run {}: {e}", cli.display())),
            };
            done(AgentCliDone { kind, outcome });
        });
    if let Err(e) = spawned {
        eprintln!("iskra-gui: cannot start agent CLI thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_target_the_pane() {
        assert_eq!(
            AgentCliKind::ForkWorktree.args(PaneId(12)),
            vec!["fork", "%12", "--wt", "--ask"]
        );
        assert_eq!(
            AgentCliKind::Handoff.args(PaneId(3)),
            vec!["handoff", "%3", "--ask"]
        );
    }

    #[test]
    fn classifies_exit_status() {
        assert_eq!(
            classify(Some(0), "forked %1 (claude-code) pane=4\nmore", ""),
            AgentCliOutcome::Done("forked %1 (claude-code) pane=4".into())
        );
        assert_eq!(
            classify(Some(130), "", "error: cancelled"),
            AgentCliOutcome::Cancelled
        );
        assert_eq!(
            classify(
                Some(3),
                "",
                "\nerror: pane %1 has no agent session; install…\n"
            ),
            AgentCliOutcome::Failed("pane %1 has no agent session; install…".into())
        );
        assert_eq!(
            classify(None, "", ""),
            AgentCliOutcome::Failed("the iskra CLI failed".into())
        );
    }
}
