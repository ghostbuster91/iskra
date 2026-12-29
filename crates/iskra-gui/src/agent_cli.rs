//! GUI triggers for agent interop (Slice 8F): fork, fork into a worktree, cross-review and
//! hand off the focused pane's agent.
//!
//! The GUI does no git or transcript IO. Each action runs the `iskra` CLI with the GUI's socket,
//! on a short-lived thread that waits for it, and reports the outcome back to the event loop so
//! failures show up as a toast. Questions (branch name, handoff target) are asked by the CLI
//! itself through the `iskra input` / `iskra pick` UI prompts (`--ask`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use iskra_proto::PaneId;
use iskra_proto::remote::RemoteTarget;

/// How the GUI runs the `iskra` CLI: the sibling binary against this GUI's socket, or `iskra` on
/// the remote host through the `iskra remote` ssh master (ADR-0014), so git, worktrees and agent
/// transcripts are handled where the panes live.
#[derive(Debug, Clone)]
pub enum CliRunner {
    Local { cli: PathBuf, socket: PathBuf },
    Remote(RemoteTarget),
}

impl CliRunner {
    /// A ready-to-spawn `iskra <args>`, which reads `config`, the window's own (`--config`),
    /// unless it runs on another host.
    pub fn command<S: AsRef<str>>(&self, args: &[S], config: &Path) -> Command {
        match self {
            Self::Local { cli, socket } => {
                let mut cmd = Command::new(cli);
                cmd.args(args.iter().map(AsRef::as_ref))
                    .env("ISKRA_SOCKET", socket)
                    .env("ISKRA_CONFIG", config)
                    .env_remove("ISKRA_PANE");
                cmd
            }
            Self::Remote(target) => {
                let mut cmd = Command::new(&target.ssh);
                cmd.args(target.iskra_args(args));
                cmd
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCliKind {
    Fork,
    ForkWorktree,
    /// A new worktree with a fresh agent, whether or not the pane has one to fork.
    NewWorktree,
    Review,
    Handoff,
    /// Ask the worktree's agent to commit and merge (`iskra wt finish` → `/iskra:merge`).
    FinishWorktree,
}

impl AgentCliKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Fork => "Fork",
            Self::ForkWorktree => "Fork into worktree",
            Self::NewWorktree => "New worktree",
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
            // A pane with no agent gets a fresh worktree and agent instead of a fork.
            Self::ForkWorktree => &["fork", &p, "--wt", "--ask", "--or-new"],
            Self::NewWorktree => &["fork", &p, "--wt", "--ask", "--new"],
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
            let msg = error_line(stderr).unwrap_or("the iskra CLI failed");
            AgentCliOutcome::Failed(msg.to_string())
        }
    }
}

/// What the CLI failed with: its last `error:` line, since warnings and the output of hooks come
/// before it, else the first line there is.
pub fn error_line(stderr: &str) -> Option<&str> {
    let mut lines = stderr.lines().map(str::trim);
    lines
        .clone()
        .rev()
        .find_map(|l| Some(l.strip_prefix("error:")?.trim()).filter(|l| !l.is_empty()))
        .or_else(|| lines.find(|l| !l.is_empty()))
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

/// Run `iskra <kind args>` through `runner` in the background; `done` is called from the waiting
/// thread with the outcome. Capped at [`MAX_CONCURRENT_AGENT_CLI`] concurrent runs.
pub fn spawn(
    runner: &CliRunner,
    config: &Path,
    kind: AgentCliKind,
    pane: PaneId,
    done: impl FnOnce(AgentCliDone) + Send + 'static,
) {
    let cmd = runner.command(&kind.args(pane), config);
    spawn_command(cmd, move |outcome| done(AgentCliDone { kind, outcome }));
}

/// A layout the window asked `iskra layout-apply` for, and how that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutApplied {
    pub layout: String,
    pub outcome: AgentCliOutcome,
}

/// The `iskra` arguments that open `layout` as a tab of `session`, starting in `cwd`. The `iskra`
/// that runs them reads the layout from its own config: on another host, that host's.
pub fn layout_args(layout: &str, session: &str, cwd: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "layout-apply".to_string(),
        "--session".to_string(),
        session.to_string(),
    ];
    if let Some(cwd) = cwd {
        args.extend(["--cwd".to_string(), cwd.to_string()]);
    }
    args.extend(["--".to_string(), layout.to_string()]);
    args
}

/// Run `iskra layout-apply` with `args` ([`layout_args`]) through `runner`, wait for it here and
/// say how it ended.
pub fn apply_layout(runner: &CliRunner, config: &Path, args: &[String]) -> AgentCliOutcome {
    run(runner.command(args, config))
}

/// [`apply_layout`] in the background; `done` is called from the waiting thread. Shares the cap
/// of [`spawn`].
pub fn spawn_layout(
    runner: &CliRunner,
    config: &Path,
    layout: String,
    args: &[String],
    done: impl FnOnce(LayoutApplied) + Send + 'static,
) {
    let cmd = runner.command(args, config);
    spawn_command(cmd, move |outcome| done(LayoutApplied { layout, outcome }));
}

fn run(mut cmd: Command) -> AgentCliOutcome {
    match cmd.stdin(Stdio::null()).output() {
        Ok(out) => classify(
            out.status.code(),
            &String::from_utf8_lossy(&out.stdout),
            &String::from_utf8_lossy(&out.stderr),
        ),
        Err(e) => AgentCliOutcome::Failed(format!(
            "cannot run {}: {e}",
            cmd.get_program().to_string_lossy()
        )),
    }
}

fn spawn_command(cmd: Command, done: impl FnOnce(AgentCliOutcome) + Send + 'static) {
    let Some(slot) = ActiveSlot::try_acquire() else {
        done(AgentCliOutcome::Failed(
            "too many iskra commands already running".to_string(),
        ));
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("iskra-agent-cli".to_string())
        .spawn(move || {
            let _slot = slot;
            done(run(cmd));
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
            vec!["fork", "%12", "--wt", "--ask", "--or-new"]
        );
        assert_eq!(
            AgentCliKind::NewWorktree.args(PaneId(12)),
            vec!["fork", "%12", "--wt", "--ask", "--new"]
        );
        assert_eq!(
            AgentCliKind::Handoff.args(PaneId(3)),
            vec!["handoff", "%3", "--ask"]
        );
    }

    #[test]
    fn remote_runner_runs_iskra_over_the_ssh_master() {
        let runner = CliRunner::Remote(RemoteTarget {
            host: "box".into(),
            control: PathBuf::from("/run/user/1/iskra/remote/box.ctl"),
            ssh: "ssh".into(),
            remote_bin: "iskra".into(),
        });
        let cmd = runner.command(
            &AgentCliKind::ForkWorktree.args(PaneId(12)),
            Path::new("/home/me/x.toml"),
        );
        assert_eq!(cmd.get_program(), "ssh");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.last().unwrap(), "iskra fork %12 --wt --ask --or-new");
        assert!(args.contains(&"box".to_string()));
        // That file is on this machine.
        assert_eq!(cmd.get_envs().count(), 0);
    }

    #[test]
    fn local_runner_uses_the_windows_socket_and_config() {
        let runner = CliRunner::Local {
            cli: "iskra".into(),
            socket: "/run/iskra.sock".into(),
        };
        let cmd = runner.command(
            &AgentCliKind::Fork.args(PaneId(12)),
            Path::new("/home/me/x.toml"),
        );
        let env = |name: &str| cmd.get_envs().find(|(k, _)| *k == name)?.1;
        assert_eq!(env("ISKRA_SOCKET"), Some("/run/iskra.sock".as_ref()));
        assert_eq!(env("ISKRA_CONFIG"), Some("/home/me/x.toml".as_ref()));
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
            classify(
                Some(1),
                "",
                "iskra config warning: unknown key `x`\nerror: from a hook\nerror: no such branch\n"
            ),
            AgentCliOutcome::Failed("no such branch".into())
        );
        assert_eq!(
            classify(None, "", ""),
            AgentCliOutcome::Failed("the iskra CLI failed".into())
        );
    }
}
