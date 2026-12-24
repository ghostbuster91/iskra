//! Slice 8: agent session identity (`iskra set-agent-session`) and acting on another pane's
//! agent conversation (`iskra fork`, in place or into a new git worktree).
//!
//! The server only stores the opaque `WireAgentSession` record. Everything agent-specific
//! (argv templates, git, worktrees) happens here, in the CLI process (ADR-0011).

use std::cell::RefCell;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use iskra_config::Config;
use iskra_config::agent_adapters::{
    AgentAdapter, canonical_app, expand_argv, known_apps, resolve_adapter,
};
use iskra_proto::process::ProcessStat;
use iskra_proto::{
    ClientMsg, PaneId, PaneOverview, RequestId, ServerMsg, SessionOverview, SplitAxis,
    WireAgentReport, WireAgentSession, WireReply, WireRequest, WireUiPromptKind,
    WireUiPromptResult,
};

use crate::wt::{self, WtCreateOpts};
use crate::{AgentLaunch, env_pane, pane_option, resolve_single_pane, rpc};

/// Exit code for "the source pane has no agent session / no such capability" (as `send` uses 3
/// for a refused delivery: the request was understood but can't be done in the current state).
pub const EXIT_NO_SESSION: i32 = 3;

/// The value after the flag at `args[*i]`, advancing `i` past it.
pub(crate) fn take_value(args: &[String], i: &mut usize) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value after {}", args[*i - 1]))
}

pub struct CliError {
    pub code: i32,
    pub message: String,
}

impl From<String> for CliError {
    fn from(message: String) -> Self {
        Self { code: 1, message }
    }
}

pub(crate) fn no_session(message: String) -> CliError {
    CliError {
        code: EXIT_NO_SESSION,
        message,
    }
}

/// Exit code when the user cancels an `--ask` prompt.
pub const EXIT_CANCELLED: i32 = 130;

/// Ask the user through an attached GUI (`iskra input` / `iskra pick` machinery).
pub(crate) fn ask_ui(
    socket: &Path,
    session: &str,
    prompt: WireUiPromptKind,
) -> Result<Vec<String>, CliError> {
    match rpc(
        socket,
        ClientMsg::RequestUiPrompt {
            session: Some(session.to_string()),
            prompt,
        },
    )? {
        ServerMsg::UiPromptResponse {
            result: WireUiPromptResult::Submitted { values, .. },
            ..
        } => Ok(values),
        ServerMsg::UiPromptResponse { .. } => Err(CliError {
            code: EXIT_CANCELLED,
            message: "cancelled".to_string(),
        }),
        ServerMsg::Error { message } => Err(message.into()),
        other => Err(format!("unexpected reply: {other:?}").into()),
    }
}

pub(crate) fn ask_text(
    socket: &Path,
    session: &str,
    title: &str,
    placeholder: Option<&str>,
    initial: &str,
    required: bool,
) -> Result<String, CliError> {
    let values = ask_ui(
        socket,
        session,
        WireUiPromptKind::Input {
            title: title.to_string(),
            placeholder: placeholder.map(str::to_string),
            initial_value: initial.to_string(),
            confirm_label: None,
            password: false,
            required,
        },
    )?;
    Ok(values.into_iter().next().unwrap_or_default())
}

/// Ask for a new worktree's branch, prefilled with `suggested`. The prompt stays open until it has
/// a name; should a blank one come back all the same, it is an error, never the suggestion the user
/// cleared.
fn ask_branch(
    socket: &Path,
    session: &str,
    title: &str,
    suggested: &str,
) -> Result<String, CliError> {
    let asked = ask_text(socket, session, title, Some("branch name"), suggested, true)?;
    match asked.trim() {
        "" => Err("the branch name is empty; no worktree was created"
            .to_string()
            .into()),
        b => Ok(b.to_string()),
    }
}

// ---------------------------------------------------------------------------------------------
// iskra set-agent-session
// ---------------------------------------------------------------------------------------------

/// What a Claude Code hook payload asks for.
#[derive(Debug, PartialEq, Eq)]
enum HookAction {
    Report(WireAgentReport),
    /// The agent is being ended, by a signal say. The user did not end the conversation.
    Killed {
        id: Option<String>,
    },
    Ignore,
}

/// Map a Claude Code `SessionStart` / `SessionEnd` hook payload to an action.
fn claude_hook_action(input: &str, app: &str) -> Result<HookAction, String> {
    let v: serde_json::Value = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let str_field = |k: &str| v.get(k).and_then(serde_json::Value::as_str);
    match str_field("hook_event_name") {
        Some("SessionStart") => {
            let id = str_field("session_id")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "hook input has no `session_id`".to_string())?;
            Ok(HookAction::Report(WireAgentReport::Started(
                WireAgentSession {
                    app: app.to_string(),
                    id: id.to_string(),
                    transcript: str_field("transcript_path")
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    cwd: str_field("cwd")
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                },
            )))
        }
        Some("SessionEnd") => {
            let id = str_field("session_id")
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            match str_field("reason") {
                None | Some("other") => Ok(HookAction::Killed { id }),
                Some(_) => Ok(HookAction::Report(WireAgentReport::Ended { id })),
            }
        }
        _ => Ok(HookAction::Ignore),
    }
}

pub fn set_agent_session_usage() -> &'static str {
    "usage: iskra set-agent-session [--pane ID] (--app A --id ID [--transcript PATH] [--cwd DIR] | --from-claude-hook [--app A] | --clear) [--owner PID]"
}

/// The agent that started this process as a hook. Agents give a hook a session of its own, so it
/// is the parent of that session's leader, however many shells are in between. `None` for a hook
/// that shares the pane's terminal: the leader is the pane's shell then.
fn hook_owner(hook: u32) -> Option<u32> {
    let hook = ProcessStat::of(hook).filter(|p| p.terminal == 0)?;
    Some(ProcessStat::of(hook.session)?.parent)
}

/// `iskra set-agent-session`. With `--from-claude-hook` it is a hook: it reads the hook JSON
/// from stdin, prints nothing, and always exits 0 so it can never disturb the agent.
pub fn run_set_agent_session(socket: &Path, args: &[String]) -> Result<(), CliError> {
    let mut pane: Option<PaneId> = None;
    let mut app: Option<String> = None;
    let mut id: Option<String> = None;
    let mut transcript: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut from_hook = false;
    let mut clear = false;
    let mut owner: Option<u32> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" | "-p" => {
                let raw = take_value(args, &mut i)?;
                pane = Some(pane_option(socket, &raw)?);
            }
            "--owner" => {
                let raw = take_value(args, &mut i)?;
                owner = Some(raw.parse().map_err(|_| format!("invalid pid `{raw}`"))?);
            }
            "--app" | "-a" => app = Some(take_value(args, &mut i)?),
            "--id" => id = Some(take_value(args, &mut i)?),
            "--transcript" => transcript = Some(take_value(args, &mut i)?),
            "--cwd" => cwd = Some(take_value(args, &mut i)?),
            "--from-claude-hook" => from_hook = true,
            "--clear" => clear = true,
            other => {
                return Err(
                    format!("unknown argument `{other}`\n{}", set_agent_session_usage()).into(),
                );
            }
        }
        i += 1;
    }

    if from_hook {
        // Hook mode: silent, never fails the agent's hook.
        let Some(pane) = pane.or_else(env_pane) else {
            return Ok(());
        };
        let mut input = String::new();
        if std::io::stdin()
            .take(1024 * 1024)
            .read_to_string(&mut input)
            .is_err()
        {
            return Ok(());
        }
        let app = app.unwrap_or_else(|| "claude-code".to_string());
        let owner = owner.or_else(|| hook_owner(std::process::id()));
        let report = match claude_hook_action(&input, &app) {
            Ok(HookAction::Report(report)) => report,
            // The server sees by itself that the agent is gone, when it knows its process.
            Ok(HookAction::Killed { id }) if owner.is_none() => WireAgentReport::Ended { id },
            Ok(HookAction::Killed { .. } | HookAction::Ignore) | Err(_) => return Ok(()),
        };
        let _ = rpc(
            socket,
            ClientMsg::SetAgentSession {
                pane,
                report,
                owner,
            },
        );
        return Ok(());
    }

    let pane = pane.or_else(env_pane).ok_or_else(|| {
        "no pane specified (pass --pane ID or run inside an iskra pane with $ISKRA_PANE)"
            .to_string()
    })?;
    let report = if clear {
        WireAgentReport::Ended { id: None }
    } else {
        let (Some(app), Some(id)) = (app, id) else {
            return Err(set_agent_session_usage().to_string().into());
        };
        WireAgentReport::Started(WireAgentSession {
            app,
            id,
            transcript,
            cwd,
        })
    };
    let msg = ClientMsg::SetAgentSession {
        pane,
        report,
        owner,
    };
    match rpc(socket, msg)? {
        ServerMsg::Ok => Ok(()),
        ServerMsg::Error { message } => Err(message.into()),
        other => Err(format!("unexpected reply: {other:?}").into()),
    }
}

// ---------------------------------------------------------------------------------------------
// iskra resume
// ---------------------------------------------------------------------------------------------

/// `iskra resume`: go on with the conversation this pane had before the daemon was started again
/// (ADR-0037). zsh enters it by itself at the first prompt. Becomes the agent, so it only returns
/// when there is nothing to run.
pub fn run_resume(socket: &Path, args: &[String]) -> Result<(), CliError> {
    if let Some(arg) = args.first() {
        return Err(format!("unknown argument `{arg}`\nusage: iskra resume").into());
    }
    let pane = env_pane().ok_or_else(|| "run it inside an iskra pane".to_string())?;
    // First: the server hands the conversation out once, and a config with an error can be mended.
    let config = load_config()?;
    let request = ClientMsg::Request {
        id: RequestId(1),
        request: WireRequest::TakeRestoredAgentSession { pane },
    };
    let session = match rpc(socket, request)? {
        ServerMsg::Reply {
            reply: WireReply::AgentSession(session),
            ..
        } => session.ok_or_else(|| "this pane has no conversation to resume".to_string())?,
        ServerMsg::Reply {
            reply: WireReply::Error { message },
            ..
        }
        | ServerMsg::Error { message } => return Err(message.into()),
        other => return Err(format!("unexpected reply: {other:?}").into()),
    };
    let argv = resume_argv(&config, &session)?;
    let Some((program, args)) = argv.split_first() else {
        return Ok(());
    };
    let mut command = std::process::Command::new(program);
    command.args(args);
    if let Some(dir) = &session.cwd {
        command.current_dir(dir).env("PWD", dir);
    }
    let error = std::os::unix::process::CommandExt::exec(&mut command);
    Err(format!("not resumed: {program}: {error}").into())
}

/// The user's command for going on with `session`; empty when they want none.
fn resume_argv(cfg: &Config, session: &WireAgentSession) -> Result<Vec<String>, CliError> {
    let adapter = adapter_for(cfg, &session.app)?;
    let template = adapter.resume.ok_or_else(|| {
        no_session(format!(
            "not resumed: agent `{0}` has no resume command; set `[agents.adapters.{0}] resume`",
            session.app
        ))
    })?;
    if template.is_empty() {
        return Ok(template);
    }
    if let Some(dir) = session.cwd.as_ref().filter(|d| !Path::new(d).is_dir()) {
        return Err(format!("not resumed: {dir} is gone").into());
    }
    // An agent writes it with the first message: without one there is nothing to go on with.
    if session
        .transcript
        .as_ref()
        .is_some_and(|f| !Path::new(f).exists())
    {
        let message = "not resumed: the conversation has no message, or its transcript is gone";
        return Err(message.to_string().into());
    }
    Ok(expand_argv(&template, Some(&session.id), None)?)
}

// ---------------------------------------------------------------------------------------------
// Shared lookup
// ---------------------------------------------------------------------------------------------

/// A source pane and the agent conversation in it.
pub struct SourceAgent {
    pub pane: PaneId,
    pub session_name: String,
    pub session_cwd: Option<String>,
    pub pane_cwd: Option<String>,
    pub session: WireAgentSession,
}

impl SourceAgent {
    /// The agent's own cwd (from its hook), else the pane's.
    pub fn cwd(&self) -> Option<&str> {
        self.session.cwd.as_deref().or(self.pane_cwd.as_deref())
    }
}

pub(crate) fn find_pane(
    overview: &[SessionOverview],
    pane: PaneId,
) -> Option<(&SessionOverview, &PaneOverview)> {
    overview.iter().find_map(|s| {
        s.tabs
            .iter()
            .flat_map(|t| t.panes.iter())
            .chain(s.floating.iter())
            .find(|p| p.id == pane)
            .map(|p| (s, p))
    })
}

pub(crate) fn get_overview(socket: &Path) -> Result<Vec<SessionOverview>, String> {
    match rpc(socket, ClientMsg::GetOverview)? {
        ServerMsg::OverviewUpdate(ov) => Ok(ov),
        ServerMsg::Error { message } => Err(message),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// A source pane, with or without a reported agent session (`review`/`handoff` work without one).
pub struct SourcePane {
    pub pane: PaneId,
    pub session_name: String,
    pub session_cwd: Option<String>,
    pub pane_cwd: Option<String>,
    /// Agent app: the session record's, else the pane's OSC 7501 `app`.
    pub app: Option<String>,
    pub session: Option<WireAgentSession>,
}

impl SourcePane {
    pub fn cwd(&self) -> Option<&str> {
        self.session
            .as_ref()
            .and_then(|s| s.cwd.as_deref())
            .or(self.pane_cwd.as_deref())
    }
}

/// Resolve `target` (or `$ISKRA_PANE`) to a pane.
pub fn resolve_source_pane(socket: &Path, target: Option<&str>) -> Result<SourcePane, CliError> {
    let overview = get_overview(socket)?;
    let pane = match target {
        Some(t) => resolve_single_pane(&overview, t)
            .map_err(|(code, message)| CliError { code, message })?,
        None => env_pane().ok_or_else(|| {
            "no source pane (pass a pane, or run inside an iskra pane with $ISKRA_PANE)".to_string()
        })?,
    };
    let (s, p) = find_pane(&overview, pane).ok_or_else(|| format!("pane {} not found", pane.0))?;
    let app = p
        .agent_session
        .as_ref()
        .map(|a| a.app.clone())
        .or_else(|| p.agent.as_ref().and_then(|a| a.app.clone()));
    Ok(SourcePane {
        pane,
        session_name: s.name.clone(),
        session_cwd: s.cwd.clone(),
        pane_cwd: p.cwd.clone(),
        app,
        session: p.agent_session.clone(),
    })
}

impl SourcePane {
    /// No agent here at all: no session record and no OSC 7501 `app`.
    fn has_no_agent(&self) -> bool {
        self.session.is_none() && self.app.is_none()
    }

    /// This pane as a fork source; it must have a reported agent session.
    fn into_agent(self) -> Result<SourceAgent, CliError> {
        let Some(session) = self.session else {
            return Err(no_session(format!(
                "pane %{} has no agent session; install the `iskra set-agent-session \
                 --from-claude-hook` SessionStart/SessionEnd hook (docs/workflows.md)",
                self.pane.0
            )));
        };
        Ok(SourceAgent {
            pane: self.pane,
            session_name: self.session_name,
            session_cwd: self.session_cwd,
            pane_cwd: self.pane_cwd,
            session,
        })
    }
}

/// The user's config. Tests get the defaults: whoever runs them may have a `[worktree] dir` and
/// hooks of their own, which a test must neither depend on nor touch.
pub(crate) fn load_config() -> Result<Config, String> {
    if cfg!(test) {
        return Ok(Config::default());
    }
    let (cfg, warnings) = crate::load_user_config()?;
    for w in warnings {
        eprintln!("iskra config warning: {w}");
    }
    Ok(cfg)
}

fn adapter_for(cfg: &Config, app: &str) -> Result<AgentAdapter, CliError> {
    resolve_adapter(app, &cfg.agents.adapters).ok_or_else(|| {
        no_session(format!(
            "no adapter for agent `{app}`; add `[agents.adapters.{app}]` to the config"
        ))
    })
}

fn fork_argv(
    adapter: &AgentAdapter,
    src: &SourceAgent,
    prompt: Option<&str>,
) -> Result<Vec<String>, CliError> {
    let template = adapter.fork.as_ref().ok_or_else(|| {
        no_session(format!(
            "agent `{}` has no fork command; set `[agents.adapters.{}] fork`",
            src.session.app, src.session.app
        ))
    })?;
    Ok(expand_argv(template, Some(&src.session.id), prompt)?)
}

// ---------------------------------------------------------------------------------------------
// iskra fork
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placement {
    Right,
    Down,
    Tab,
    Popup,
}

impl Placement {
    pub(crate) fn parse(flag: &str) -> Option<Self> {
        match flag {
            "--right" | "-h" => Some(Self::Right),
            "--down" | "-v" => Some(Self::Down),
            "--tab" => Some(Self::Tab),
            "--popup" => Some(Self::Popup),
            _ => None,
        }
    }
}

/// Open `argv` next to `src_pane` (split), in a new tab of its session, or in a popup.
/// Returns the new pane (`None` for a popup, whose reply carries no id).
pub(crate) fn open_placed(
    socket: &Path,
    session_name: &str,
    src_pane: PaneId,
    placement: Placement,
    cwd: Option<String>,
    argv: Vec<String>,
    focus: bool,
) -> Result<Option<PaneId>, CliError> {
    let session = Some(session_name.to_string());
    let reply = match placement {
        Placement::Right | Placement::Down => rpc(
            socket,
            ClientMsg::SplitPane {
                session,
                pane: Some(src_pane),
                axis: if placement == Placement::Right {
                    SplitAxis::Horizontal
                } else {
                    SplitAxis::Vertical
                },
                ratio: 0.5,
                cwd,
                command: Some(argv),
                focus,
            },
        )?,
        Placement::Tab => rpc(
            socket,
            ClientMsg::NewTab {
                session,
                name: None,
                cwd,
                command: Some(argv),
                focus,
            },
        )?,
        Placement::Popup => rpc(
            socket,
            ClientMsg::OpenPopup {
                session,
                width_pct: 90,
                height_pct: 90,
                cwd,
                command: Some(argv),
            },
        )?,
    };
    match reply {
        ServerMsg::PaneCreated { pane, .. } => Ok(Some(pane)),
        ServerMsg::Ok => Ok(None),
        ServerMsg::Error { message } => Err(message.into()),
        other => Err(format!("unexpected reply: {other:?}").into()),
    }
}

pub(crate) fn pane_id_or_null(p: Option<PaneId>) -> String {
    p.map(|p| p.0.to_string())
        .unwrap_or_else(|| "null".to_string())
}

pub fn fork_usage() -> &'static str {
    "usage: iskra fork [<pane>] [--right|--down|--tab|--popup] [-p PROMPT] [-b] [--json]\n       \
     iskra fork [<pane>] --wt [BRANCH | --ask] [--or-new | --new] [--layout L] [--session S] [--no-carry] [-p PROMPT] [-b] [--json]"
}

pub fn run_fork(socket: &Path, args: &[String]) -> Result<(), CliError> {
    let mut target: Option<String> = None;
    let mut placement = Placement::Right;
    let mut prompt: Option<String> = None;
    let mut background = false;
    let mut as_json = false;
    let mut wt_mode = false;
    let mut branch: Option<String> = None;
    let mut layout: Option<String> = None;
    let mut session: Option<String> = None;
    let mut carry = true;
    let mut ask = false;
    // `--or-new`: a fresh worktree and agent if the pane has none. `--new`: always.
    let mut or_new = false;
    let mut always_new = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            flag if Placement::parse(flag).is_some() => {
                placement = Placement::parse(flag).unwrap_or(Placement::Right);
            }
            "-p" | "--prompt" => prompt = Some(take_value(args, &mut i)?),
            "-b" | "--background" => background = true,
            "--json" => as_json = true,
            "--wt" | "--worktree" => {
                wt_mode = true;
                if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                {
                    branch = Some(next.clone());
                    i += 1;
                }
            }
            "--layout" | "-l" => layout = Some(take_value(args, &mut i)?),
            "--session" | "-s" => session = Some(take_value(args, &mut i)?),
            "--no-carry" => carry = false,
            "--ask" => ask = true,
            "--or-new" => or_new = true,
            "--new" => always_new = true,
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string());
            }
            other => return Err(format!("unknown argument `{other}`\n{}", fork_usage()).into()),
        }
        i += 1;
    }
    if !wt_mode && (layout.is_some() || session.is_some() || !carry || ask || or_new || always_new)
    {
        return Err(
            "--layout, --session, --no-carry, --ask, --or-new and --new only apply with --wt"
                .to_string()
                .into(),
        );
    }

    let src_pane = resolve_source_pane(socket, target.as_deref())?;
    if always_new || (or_new && src_pane.has_no_agent()) {
        let r = new_worktree_from_pane(
            socket,
            &src_pane,
            &NewWtOpts {
                branch: branch.as_deref(),
                ask,
                layout: layout.as_deref(),
                session: session.as_deref(),
                prompt: prompt.as_deref(),
                focus: !background,
                agent: None,
            },
        )?;
        if as_json {
            println!(
                "{}",
                serde_json::json!({
                    "source_pane": src_pane.pane.0,
                    "forked": false,
                    "handle": r.handle,
                    "branch": r.branch,
                    "path": r.path.to_string_lossy(),
                    "base": r.base,
                    "tab": r.tab,
                    "pane": r.pane,
                })
            );
        } else {
            println!(
                "new worktree `{}` ({}) at {}  tab={} pane={}",
                r.handle,
                r.branch,
                r.path.display(),
                r.tab,
                r.pane,
            );
        }
        return Ok(());
    }
    let src = src_pane.into_agent()?;
    if wt_mode {
        let r = fork_into_worktree(
            socket,
            &src,
            &ForkWtOpts {
                branch: branch.as_deref(),
                layout: layout.as_deref(),
                session: session.as_deref(),
                carry,
                prompt: prompt.as_deref(),
                focus: !background,
                ask,
            },
        )?;
        if as_json {
            println!(
                "{}",
                serde_json::json!({
                    "source_pane": src.pane.0,
                    "forked": true,
                    "handle": r.handle,
                    "branch": r.branch,
                    "path": r.path.to_string_lossy(),
                    "base": r.base,
                    "tab": r.tab,
                    "pane": r.pane,
                    "carried": {
                        "tracked": r.carried.tracked,
                        "untracked": r.carried.untracked,
                    },
                })
            );
        } else {
            println!(
                "forked %{} ({}) into worktree `{}` ({}) at {}  tab={} pane={}{}",
                src.pane.0,
                src.session.app,
                r.handle,
                r.branch,
                r.path.display(),
                r.tab,
                r.pane,
                r.carried.describe(),
            );
        }
        return Ok(());
    }

    let cfg = load_config()?;
    let adapter = adapter_for(&cfg, &src.session.app)?;
    let argv = fork_argv(&adapter, &src, prompt.as_deref())?;
    let pane = open_placed(
        socket,
        &src.session_name,
        src.pane,
        placement,
        src.cwd().map(str::to_string),
        argv,
        !background,
    )?;
    if as_json {
        println!(
            "{}",
            serde_json::json!({
                "source_pane": src.pane.0,
                "pane": pane.map(|p| p.0),
            })
        );
    } else {
        println!(
            "forked %{} ({}) pane={}",
            src.pane.0,
            src.session.app,
            pane_id_or_null(pane)
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Fork into a worktree (8C)
// ---------------------------------------------------------------------------------------------

pub struct ForkWtOpts<'a> {
    pub branch: Option<&'a str>,
    /// Ask for the branch name in the GUI (prefilled with the default) when none was given.
    pub ask: bool,
    pub layout: Option<&'a str>,
    pub session: Option<&'a str>,
    pub carry: bool,
    pub prompt: Option<&'a str>,
    pub focus: bool,
}

pub struct ForkWtResult {
    pub handle: String,
    pub branch: String,
    pub path: PathBuf,
    pub base: String,
    pub tab: u64,
    pub pane: u64,
    pub carried: Carried,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Carried {
    /// Tracked files with uncommitted changes (staged or not), applied as one diff.
    pub tracked: usize,
    /// Untracked, non-ignored files copied over.
    pub untracked: usize,
}

impl Carried {
    fn any(&self) -> bool {
        self.tracked + self.untracked > 0
    }

    pub(crate) fn describe(&self) -> String {
        if self.any() {
            format!(
                "\ncarried uncommitted changes: {} tracked, {} untracked",
                self.tracked, self.untracked
            )
        } else {
            String::new()
        }
    }
}

fn git(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

pub(crate) fn git_str(cwd: &Path, args: &[&str]) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&git(cwd, args)?).trim().to_string())
}

/// Copy the source checkout's uncommitted work into `dst` (a fresh worktree at the same commit).
/// The source is only read: no stash, no reset, no index change.
pub fn carry_changes(src_root: &Path, dst: &Path) -> Result<Carried, String> {
    let mut carried = Carried::default();

    let names = git(src_root, &["diff", "HEAD", "--name-only", "-z"])?;
    carried.tracked = names.split(|b| *b == 0).filter(|s| !s.is_empty()).count();
    if carried.tracked > 0 {
        let diff = git(src_root, &["diff", "HEAD", "--binary"])?;
        let mut child = Command::new("git")
            .args(["apply", "--whitespace=nowarn", "-"])
            .current_dir(dst)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run git apply: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            stdin
                .write_all(&diff)
                .map_err(|e| format!("failed to feed git apply: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("git apply failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "could not carry uncommitted changes into {} (the worktree was kept): {}",
                dst.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }

    let untracked = git(
        src_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    for rel in untracked.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let rel = Path::new(std::str::from_utf8(rel).map_err(|_| "non-UTF-8 path".to_string())?);
        let from = src_root.join(rel);
        let to = dst.join(rel);
        // Use `symlink_metadata` so a dangling symlink checked into git is not followed/overwritten.
        if to.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        let meta = std::fs::symlink_metadata(&from)
            .map_err(|e| format!("failed to read {}: {e}", from.display()))?;
        if meta.file_type().is_symlink() {
            let link = std::fs::read_link(&from)
                .map_err(|e| format!("failed to read link {}: {e}", from.display()))?;
            std::os::unix::fs::symlink(link, &to)
                .map_err(|e| format!("failed to copy {}: {e}", rel.display()))?;
        } else if meta.file_type().is_file() {
            std::fs::copy(&from, &to)
                .map(|_| ())
                .map_err(|e| format!("failed to copy {}: {e}", rel.display()))?;
        } else {
            // Skip FIFOs, sockets, device nodes, etc. rather than hanging on `fs::copy`.
            continue;
        }
        carried.untracked += 1;
    }
    Ok(carried)
}

/// The first prompt of a fork that moved into a worktree. Its history refers to the source
/// checkout's absolute paths, so it must be told plainly where it now lives.
pub fn orientation_prompt(
    src_pane: PaneId,
    src_root: &Path,
    wt_path: &Path,
    branch: &str,
    base: &str,
    carried: Carried,
    user_prompt: Option<&str>,
) -> String {
    let carried_s = if carried.any() { "yes" } else { "no" };
    let mut p = format!(
        "This conversation was forked from pane %{} by iskra. You are now in a git worktree at `{}` \
         on branch `{branch}` (base {}, uncommitted changes carried over: {carried_s}). The original \
         checkout at `{}` belongs to another agent: read and edit files only under `{}`. When the \
         work is finished it is merged back with `/iskra:merge` (or `iskra wt merge`).",
        src_pane.0,
        wt_path.display(),
        &base[..base.len().min(12)],
        src_root.display(),
        wt_path.display(),
    );
    match user_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(task) => {
            p.push_str("\n\n");
            p.push_str(task);
        }
        None => p.push_str(" Acknowledge briefly and wait for instructions."),
    }
    p
}

/// Lineage record written to the worktree's private git dir (`<git-dir>/iskra-fork.toml`):
/// invisible to the working tree, removed with the worktree.
pub const LINEAGE_FILE: &str = "iskra-fork.toml";

fn lineage_toml(
    src: &SourceAgent,
    src_branch: Option<&str>,
    base: &str,
    carried: Carried,
) -> String {
    let q = |s: &str| serde_json::json!(s).to_string();
    format!(
        "[forked_from]\npane = {}\napp = {}\nsession = {}\npath = {}\nbranch = {}\nsha = {}\ncarried = {}\n",
        src.pane.0,
        q(&src.session.app),
        q(&src.session.id),
        q(src.cwd().unwrap_or("")),
        q(src_branch.unwrap_or("")),
        q(base),
        carried.any(),
    )
}

/// Resolve a worktree's git directory directly from `<wt_path>/.git` without spawning `git`,
/// falling back to `git rev-parse --absolute-git-dir` only when `.git` isn't at `wt_path`.
fn fast_worktree_git_dir(wt_path: &Path) -> Option<PathBuf> {
    let dot_git = wt_path.join(".git");
    if let Ok(meta) = std::fs::symlink_metadata(&dot_git) {
        if meta.is_dir() {
            return Some(dot_git);
        }
        if meta.is_file()
            && let Ok(text) = std::fs::read_to_string(&dot_git)
            && let Some(raw) = text.lines().next().and_then(|l| l.strip_prefix("gitdir:"))
        {
            let p = Path::new(raw.trim());
            return Some(if p.is_absolute() {
                p.to_path_buf()
            } else {
                wt_path.join(p)
            });
        }
    }
    git_str(wt_path, &["rev-parse", "--absolute-git-dir"])
        .ok()
        .map(PathBuf::from)
}

/// `(branch, sha)` a worktree was forked from, if it has a lineage record.
pub fn read_lineage(wt_path: &Path) -> Option<(String, String)> {
    let git_dir = fast_worktree_git_dir(wt_path)?;
    let text = std::fs::read_to_string(git_dir.join(LINEAGE_FILE)).ok()?;
    let root = iskra_config::toml::parse(&text).ok()?;
    let f = root.get("forked_from")?.as_table()?;
    Some((
        f.get("branch")?.as_str()?.to_string(),
        f.get("sha")?.as_str()?.to_string(),
    ))
}

/// A new worktree branched from the source checkout's `HEAD`.
pub(crate) struct BranchedWorktree {
    pub(crate) src_root: PathBuf,
    pub(crate) src_branch: Option<String>,
    pub(crate) created: wt::CreatedWorktree,
    pub(crate) branch: String,
    pub(crate) base: String,
    pub(crate) carried: Carried,
}

/// Ref holding the carried state of a fork (`HEAD` + the uncommitted work copied into it).
/// `iskra wt merge` uses it to tell the source's stale copies of that work from newer edits.
pub fn carried_ref(branch: &str) -> String {
    format!("refs/iskra/carried/{branch}")
}

/// Commit the worktree's current files (tracked and untracked, minus ignored) through a
/// throwaway index, so neither the worktree's index nor any branch changes, and point
/// [`carried_ref`] at it.
fn snapshot_carried(wt_path: &Path, branch: &str) -> Result<(), String> {
    let git_dir = git_str(wt_path, &["rev-parse", "--absolute-git-dir"])?;
    let index = Path::new(&git_dir).join(format!("iskra-carried-{}.index", std::process::id()));
    let git_idx = |args: &[&str]| -> Result<String, String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(wt_path)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
        if !out.status.success() {
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let result = (|| {
        git_idx(&["read-tree", "HEAD"])?;
        git_idx(&["add", "-A"])?;
        let tree = git_idx(&["write-tree"])?;
        let commit = git_idx(&[
            "-c",
            "user.name=iskra",
            "-c",
            "user.email=iskra@localhost",
            "commit-tree",
            &tree,
            "-p",
            "HEAD",
            "-m",
            "iskra: state carried into the fork",
        ])?;
        git_idx(&["update-ref", &carried_ref(branch), &commit])
    })();
    let _ = std::fs::remove_file(&index);
    result.map(|_| ())
}

/// Top level of the git checkout the source pane works in (falling back to the session's root
/// directory when the pane itself is not inside a git repository).
fn source_root(
    src_pane: PaneId,
    src_cwd: Option<&str>,
    session_cwd: Option<&str>,
) -> Result<PathBuf, CliError> {
    if let Some(cwd) = src_cwd
        && let Ok(top) = git_str(Path::new(cwd), &["rev-parse", "--show-toplevel"])
    {
        return Ok(PathBuf::from(top));
    }
    if let Some(scwd) = session_cwd
        && let Ok(top) = git_str(Path::new(scwd), &["rev-parse", "--show-toplevel"])
    {
        return Ok(PathBuf::from(top));
    }
    match src_cwd.or(session_cwd) {
        Some(dir) => Err(format!("{dir} is not inside a git repository; --wt needs one").into()),
        None => Err(format!("pane %{}'s working directory is unknown", src_pane.0).into()),
    }
}

/// `git worktree add` a new branch at the source checkout's `HEAD`, carrying its uncommitted
/// work when `carry` (8C steps 1–4; shared by `fork --wt` and `handoff --wt`).
pub(crate) fn branch_worktree(
    src_pane: PaneId,
    src_cwd: Option<&str>,
    session_cwd: Option<&str>,
    branch: Option<&str>,
    carry: bool,
) -> Result<BranchedWorktree, CliError> {
    let src_root = source_root(src_pane, src_cwd, session_cwd)?;
    let base = git_str(&src_root, &["rev-parse", "HEAD"])?;
    let src_branch = git_str(&src_root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
    let branch = match branch {
        Some(b) => b.to_string(),
        None => wt::next_free_branch(&src_root, "fork")?,
    };
    let carried = RefCell::new(Carried::default());
    let carry_hook = |dst: &Path| -> Result<(), String> {
        let c = carry_changes(&src_root, dst)?;
        // Snapshot carried changes BEFORE `apply_file_ops` and `post_create` hooks run so files
        // written by hooks are not misattributed to carried worktree edits.
        if c.any() {
            snapshot_carried(dst, &branch)?;
        } else {
            let _ = git_str(&src_root, &["update-ref", "-d", &carried_ref(&branch)]);
        }
        *carried.borrow_mut() = c;
        Ok(())
    };
    let created = wt::create_worktree(
        &src_root,
        &WtCreateOpts {
            branch: &branch,
            base: Some(&base),
            handle: None,
            no_hooks: false,
            no_file_ops: false,
            require_new: true,
        },
        carry.then_some(&carry_hook as wt::BeforeHooks),
    )?;
    let carried = carried.into_inner();
    if !carry {
        let _ = git_str(&src_root, &["update-ref", "-d", &carried_ref(&branch)]);
    }
    // The merge target for `iskra wt merge` and the `/iskra:merge` skill. `git branch -d`
    // removes it together with the branch.
    if let Some(src_branch) = &src_branch {
        let _ = git_str(
            &src_root,
            &[
                "config",
                "--",
                &format!("branch.{branch}.iskra-base"),
                src_branch,
            ],
        );
    }
    Ok(BranchedWorktree {
        src_root,
        src_branch,
        created,
        branch,
        base,
        carried,
    })
}

pub fn fork_into_worktree(
    socket: &Path,
    src: &SourceAgent,
    opts: &ForkWtOpts,
) -> Result<ForkWtResult, CliError> {
    let cfg = load_config()?;
    let adapter = adapter_for(&cfg, &src.session.app)?;
    // Fail on a missing fork command before touching git.
    fork_argv(&adapter, src, Some("probe"))?;

    let src_cwd = src.cwd().map(str::to_string);
    let branch = match opts.branch {
        Some(b) => Some(b.to_string()),
        None if opts.ask => {
            let root = source_root(src.pane, src_cwd.as_deref(), src.session_cwd.as_deref())?;
            let default = wt::next_free_branch(&root, "fork")?;
            Some(ask_branch(
                socket,
                &src.session_name,
                &format!("Fork pane {} into a new worktree: branch", src.pane.0),
                &default,
            )?)
        }
        None => None,
    };
    let b = branch_worktree(
        src.pane,
        src_cwd.as_deref(),
        src.session_cwd.as_deref(),
        branch.as_deref(),
        opts.carry,
    )?;
    if let Ok(git_dir) = git_str(&b.created.path, &["rev-parse", "--absolute-git-dir"]) {
        let _ = std::fs::write(
            Path::new(&git_dir).join(LINEAGE_FILE),
            lineage_toml(src, b.src_branch.as_deref(), &b.base, b.carried),
        );
    }
    let BranchedWorktree {
        src_root,
        created,
        branch,
        base,
        carried,
        ..
    } = b;

    let first_prompt = orientation_prompt(
        src.pane,
        &src_root,
        &created.path,
        &branch,
        &base,
        carried,
        opts.prompt,
    );
    let argv = fork_argv(&adapter, src, Some(&first_prompt))?;
    let (tab, pane) = wt::open_worktree_tab(
        socket,
        &created,
        opts.layout,
        opts.session.or(Some(&src.session_name)),
        &AgentLaunch::Argv(&argv),
        opts.focus,
    )?;
    Ok(ForkWtResult {
        handle: created.handle.clone(),
        branch,
        path: created.path.clone(),
        base,
        tab: tab.0,
        pane: pane.0,
        carried,
    })
}

// ---------------------------------------------------------------------------------------------
// A fresh worktree and agent, nothing forked (`fork --wt --or-new` / `--new`)
// ---------------------------------------------------------------------------------------------

pub(crate) struct NewWtOpts<'a> {
    pub branch: Option<&'a str>,
    /// Ask for the branch name in the GUI (prefilled with the default) when none was given.
    pub ask: bool,
    pub layout: Option<&'a str>,
    pub session: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub focus: bool,
    /// Agent command to start; `[worktree] default_agent` when `None`.
    pub agent: Option<&'a str>,
}

pub(crate) struct NewWtResult {
    pub handle: String,
    pub branch: String,
    pub path: PathBuf,
    pub base: String,
    pub tab: u64,
    pub pane: u64,
}

/// A new worktree on a `wt/<source>-N` (or the given) branch at the pane's checkout `HEAD`, with
/// nothing carried over, opened in a layout tab running a fresh agent. Like a fork, it records
/// the source branch as `branch.<new>.iskra-base`, so `iskra wt merge` / `wt finish` merge it back.
pub(crate) fn new_worktree_from_pane(
    socket: &Path,
    src: &SourcePane,
    opts: &NewWtOpts,
) -> Result<NewWtResult, CliError> {
    let src_cwd = src.cwd();
    let branch = match opts.branch {
        Some(b) => b.to_string(),
        None => {
            let default = wt::next_free_branch(
                &source_root(src.pane, src_cwd, src.session_cwd.as_deref())?,
                "wt",
            )?;
            if opts.ask {
                ask_branch(
                    socket,
                    &src.session_name,
                    &format!("New worktree from pane {}: branch", src.pane.0),
                    &default,
                )?
            } else {
                default
            }
        }
    };
    let b = branch_worktree(
        src.pane,
        src_cwd,
        src.session_cwd.as_deref(),
        Some(&branch),
        false,
    )?;
    let agent = opts
        .agent
        .map(str::to_string)
        .unwrap_or_else(|| b.created.cfg.worktree.default_agent.clone());
    let (tab, pane) = wt::open_worktree_tab(
        socket,
        &b.created,
        opts.layout,
        opts.session.or(Some(&src.session_name)),
        &AgentLaunch::Fresh {
            agent: &agent,
            prompt: opts.prompt,
        },
        opts.focus,
    )?;
    Ok(NewWtResult {
        handle: b.created.handle.clone(),
        path: b.created.path.clone(),
        branch: b.branch,
        base: b.base,
        tab: tab.0,
        pane: pane.0,
    })
}

// ---------------------------------------------------------------------------------------------
// Shared: picking another agent
// ---------------------------------------------------------------------------------------------

pub(crate) fn on_path(bin: &str) -> bool {
    if bin.contains('/') {
        return Path::new(bin).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file()))
}

/// `wanted` if given, else `preferred` (config), else the first installed adapter (in
/// preference order) that has `has(adapter)` and differs from `source_app`.
pub(crate) fn pick_agent(
    cfg: &Config,
    wanted: Option<&str>,
    preferred: Option<&str>,
    source_app: Option<&str>,
    has: fn(&AgentAdapter) -> bool,
    what: &str,
) -> Result<(String, AgentAdapter), CliError> {
    if let Some(app) = wanted.or(preferred) {
        let adapter = adapter_for(cfg, app)?;
        if !has(&adapter) {
            return Err(no_session(format!(
                "agent `{app}` has no {what} command; set it in `[agents.adapters.{app}]`"
            )));
        }
        return Ok((canonical_app(app).to_string(), adapter));
    }
    let source = source_app.map(canonical_app);
    for app in known_apps(&cfg.agents.adapters) {
        if Some(app.as_str()) == source {
            continue;
        }
        if let Some(adapter) = resolve_adapter(&app, &cfg.agents.adapters)
            && has(&adapter)
            && on_path(&adapter.bin)
        {
            return Ok((app, adapter));
        }
    }
    Err(no_session(format!(
        "no other installed agent with a {what} command (pass --agent)"
    )))
}

// ---------------------------------------------------------------------------------------------
// iskra review (8D)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewScope {
    /// Uncommitted changes: `git diff HEAD`.
    Worktree,
    /// Staged changes: `git diff --cached`.
    Staged,
    /// Everything since the base branch, committed or not: `git diff <merge-base>`.
    Branch,
}

pub const DEFAULT_REVIEW_PROMPT: &str = "Perform a strict, read-only code review of the changes \
{source_app} made in this repository{branch}. Do not edit files, create commits or run commands \
that change state. Inspect the changes with `{diff_cmd}` (and `git status`). Look for bugs, \
unhandled edge cases, security issues, races, regressions and missing tests. Report each finding \
with its exact file path and line number, most severe first; say so plainly if you find nothing.";

pub fn review_prompt(
    template: &str,
    diff_cmd: &str,
    source_app: Option<&str>,
    branch: Option<&str>,
) -> String {
    let app_val = source_app
        .map(|a| format!("the `{a}` agent"))
        .unwrap_or_else(|| "the previous agent".to_string());
    let branch_val = branch
        .map(|b| format!(" on branch `{b}`"))
        .unwrap_or_default();
    let pairs = [
        ("{diff_cmd}", diff_cmd),
        ("{source_app}", app_val.as_str()),
        ("{branch}", branch_val.as_str()),
    ];
    let mut out = String::with_capacity(template.len() + 64);
    let mut rest = template;
    while !rest.is_empty() {
        let next = pairs
            .iter()
            .filter_map(|&(pat, val)| rest.find(pat).map(|idx| (idx, pat.len(), val)))
            .min_by_key(|&(idx, _, _)| idx);
        match next {
            Some((idx, pat_len, val)) => {
                out.push_str(&rest[..idx]);
                out.push_str(val);
                rest = &rest[idx + pat_len..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// Whether `cwd` is a linked worktree (not the main checkout).
fn is_linked_worktree(cwd: &Path) -> bool {
    match (
        git_str(cwd, &["rev-parse", "--absolute-git-dir"]),
        git_str(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ),
    ) {
        (Ok(a), Ok(b)) => a != b,
        _ => false,
    }
}

fn diff_command(
    cwd: &Path,
    scope: ReviewScope,
    base_branch: Option<&str>,
) -> Result<String, String> {
    Ok(match scope {
        ReviewScope::Worktree => "git diff HEAD".to_string(),
        ReviewScope::Staged => "git diff --cached".to_string(),
        ReviewScope::Branch => {
            let candidates: Vec<&str> = match base_branch {
                Some(b) => vec![b],
                None => vec!["main", "master"],
            };
            let mb = candidates
                .iter()
                .filter(|b| !b.starts_with('-') && !b.is_empty())
                .find_map(|b| git_str(cwd, &["merge-base", "HEAD", b]).ok())
                .ok_or_else(|| {
                    format!(
                        "no merge-base with {} (set `[worktree] base_branch` or use --scope worktree)",
                        candidates.join("/")
                    )
                })?;
            format!("git diff {}", &mb[..mb.len().min(12)])
        }
    })
}

pub fn review_usage() -> &'static str {
    "usage: iskra review [<pane>] [--agent APP] [--scope worktree|staged|branch] [--right|--down|--tab|--popup] [-b] [--json]"
}

pub fn run_review(socket: &Path, args: &[String]) -> Result<(), CliError> {
    let mut target: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut scope: Option<ReviewScope> = None;
    let mut placement = Placement::Right;
    let mut background = false;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            flag if Placement::parse(flag).is_some() => {
                placement = Placement::parse(flag).unwrap_or(Placement::Right);
            }
            "--agent" | "-a" => agent = Some(take_value(args, &mut i)?),
            "--scope" => {
                scope = Some(match take_value(args, &mut i)?.as_str() {
                    "worktree" | "uncommitted" => ReviewScope::Worktree,
                    "staged" | "cached" => ReviewScope::Staged,
                    "branch" => ReviewScope::Branch,
                    other => {
                        return Err(format!("invalid scope `{other}`\n{}", review_usage()).into());
                    }
                });
            }
            "-b" | "--background" => background = true,
            "--json" => as_json = true,
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string())
            }
            other => return Err(format!("unknown argument `{other}`\n{}", review_usage()).into()),
        }
        i += 1;
    }

    let src = resolve_source_pane(socket, target.as_deref())?;
    let cwd = src
        .cwd()
        .map(str::to_string)
        .ok_or_else(|| format!("pane %{}'s working directory is unknown", src.pane.0))?;
    let cwd_path = Path::new(&cwd);
    let top = PathBuf::from(
        git_str(cwd_path, &["rev-parse", "--show-toplevel"])
            .map_err(|_| format!("{cwd} is not inside a git repository"))?,
    );
    let mut cfg = load_config()?;
    // Apply trusted project `.iskra.toml` if present (ignore untrusted or absent project configs).
    let _ = cfg.apply_project_override_trusted(&top.join(".iskra.toml"));
    let scope = scope.unwrap_or(if is_linked_worktree(cwd_path) {
        ReviewScope::Branch
    } else {
        ReviewScope::Worktree
    });
    let branch = git_str(cwd_path, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
    let recorded_base = branch.as_deref().and_then(|br| {
        git_str(
            cwd_path,
            &["config", "--get", &format!("branch.{br}.iskra-base")],
        )
        .ok()
        .filter(|b| !b.is_empty())
    });
    let base_branch = recorded_base
        .as_deref()
        .or(cfg.worktree.base_branch.as_deref());
    let diff_cmd = diff_command(cwd_path, scope, base_branch)?;
    let (reviewer, adapter) = pick_agent(
        &cfg,
        agent.as_deref(),
        cfg.agents.reviewer.as_deref(),
        src.app.as_deref(),
        |a| a.review.is_some(),
        "review",
    )?;
    let prompt = review_prompt(
        cfg.agents
            .review_prompt
            .as_deref()
            .unwrap_or(DEFAULT_REVIEW_PROMPT),
        &diff_cmd,
        src.app.as_deref(),
        branch.as_deref(),
    );
    let template = adapter.review.as_deref().unwrap_or_default();
    let argv = expand_argv(template, None, Some(&prompt))?;
    let pane = open_placed(
        socket,
        &src.session_name,
        src.pane,
        placement,
        Some(cwd),
        argv,
        !background,
    )?;
    if as_json {
        println!(
            "{}",
            serde_json::json!({
                "source_pane": src.pane.0,
                "reviewer": reviewer,
                "diff": diff_cmd,
                "pane": pane.map(|p| p.0),
            })
        );
    } else {
        println!(
            "{reviewer} reviewing %{} (`{diff_cmd}`) pane={}",
            src.pane.0,
            pane_id_or_null(pane)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_hook_payloads() {
        let start = r#"{"session_id":"abc-1","transcript_path":"/t/abc-1.jsonl","cwd":"/w","hook_event_name":"SessionStart","source":"clear"}"#;
        assert_eq!(
            claude_hook_action(start, "claude-code").unwrap(),
            HookAction::Report(WireAgentReport::Started(WireAgentSession {
                app: "claude-code".into(),
                id: "abc-1".into(),
                transcript: Some("/t/abc-1.jsonl".into()),
                cwd: Some("/w".into()),
            }))
        );
        let end = r#"{"session_id":"abc-1","hook_event_name":"SessionEnd","reason":"clear"}"#;
        assert_eq!(
            claude_hook_action(end, "x").unwrap(),
            HookAction::Report(WireAgentReport::Ended {
                id: Some("abc-1".into())
            })
        );
        let end_empty_id = r#"{"session_id":"","hook_event_name":"SessionEnd","reason":"clear"}"#;
        assert_eq!(
            claude_hook_action(end_empty_id, "x").unwrap(),
            HookAction::Report(WireAgentReport::Ended { id: None })
        );
        // What Claude reports at logout.
        let killed = r#"{"session_id":"abc-1","hook_event_name":"SessionEnd","reason":"other"}"#;
        assert_eq!(
            claude_hook_action(killed, "x").unwrap(),
            HookAction::Killed {
                id: Some("abc-1".into())
            }
        );
        let other = r#"{"session_id":"abc-1","hook_event_name":"Stop"}"#;
        assert_eq!(claude_hook_action(other, "x").unwrap(), HookAction::Ignore);
        let no_id = r#"{"hook_event_name":"SessionStart","transcript_path":""}"#;
        assert!(claude_hook_action(no_id, "x").is_err());
        let empty_id = r#"{"hook_event_name":"SessionStart","session_id":""}"#;
        assert!(claude_hook_action(empty_id, "x").is_err());
        assert!(claude_hook_action("not json", "x").is_err());
    }

    #[test]
    fn a_hook_belongs_to_the_process_that_started_its_session() {
        use std::os::unix::process::CommandExt;
        let me = std::process::id();
        let mut hook = std::process::Command::new("sh");
        // As `"command": "true && sh -c '...'; true"` in a hook's settings.
        hook.args(["-c", "true && sh -c 'echo $$; read x; true'; true"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        // SAFETY: `setsid` is async-signal-safe.
        unsafe {
            hook.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut hook = hook.spawn().unwrap();
        let mut line = String::new();
        let out = hook.stdout.take().unwrap();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(out), &mut line).unwrap();
        let inner: u32 = line.trim().parse().unwrap();
        assert_ne!(inner, hook.id());
        assert_eq!(hook_owner(inner), Some(me));
        assert_eq!(hook_owner(hook.id()), Some(me));
        drop(hook.stdin.take());
        hook.wait().unwrap();
    }

    #[test]
    fn resuming_runs_the_users_command_with_nothing_else_from_the_record() {
        let session = |app: &str, cwd: Option<&str>, transcript: Option<&str>| WireAgentSession {
            app: app.into(),
            id: "abc-1".into(),
            transcript: transcript.map(str::to_string),
            cwd: cwd.map(str::to_string),
        };
        let builtin = Config::default();
        let run = |cfg: &Config, s: &WireAgentSession| resume_argv(cfg, s).map_err(|e| e.message);
        assert_eq!(
            run(&builtin, &session("claude-code", Some("/"), None)).unwrap(),
            ["claude", "--resume", "abc-1"]
        );
        let err = run(&builtin, &session("claude-code", Some("/no/such"), None)).unwrap_err();
        assert!(err.contains("/no/such is gone"), "{err}");
        let err = run(&builtin, &session("claude-code", None, Some("/no/t.jsonl"))).unwrap_err();
        assert!(err.contains("the conversation has no message"), "{err}");
        for app in ["codex", "somebody-else"] {
            assert!(run(&builtin, &session(app, None, None)).is_err());
        }

        let off = "[agents.adapters.claude-code]\nresume = []\n";
        let off = Config::parse_toml(off).unwrap().0;
        // Also when it could not be resumed: a user who turned it off is told nothing.
        let gone = session("claude-code", Some("/no/such"), None);
        assert!(run(&off, &gone).unwrap().is_empty());
    }

    #[test]
    fn orientation_prompt_names_both_checkouts() {
        let p = orientation_prompt(
            PaneId(12),
            Path::new("/w/repo"),
            Path::new("/w/repo__worktrees/fork-repo-1"),
            "fork/repo-1",
            "0123456789abcdef0123",
            Carried {
                tracked: 2,
                untracked: 0,
            },
            Some("try approach B"),
        );
        assert!(p.contains("pane %12"));
        assert!(p.contains("`/w/repo__worktrees/fork-repo-1` on branch `fork/repo-1`"));
        assert!(p.contains("base 0123456789ab,"));
        assert!(p.contains("carried over: yes"));
        assert!(p.contains("original checkout at `/w/repo`"));
        assert!(p.ends_with("\n\ntry approach B"));
        let q = orientation_prompt(
            PaneId(1),
            Path::new("/a"),
            Path::new("/b"),
            "x",
            "abc",
            Carried::default(),
            None,
        );
        assert!(q.contains("carried over: no"));
        assert!(q.ends_with("wait for instructions."));
    }

    fn sh(cwd: &Path, script: &str) {
        let st = Command::new("sh")
            .args(["-c", script])
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            st.status.success(),
            "{script}\nstderr: {}",
            String::from_utf8_lossy(&st.stderr).trim()
        );
    }

    #[test]
    fn carries_uncommitted_work_without_touching_source() {
        let tmp = std::env::temp_dir().join(format!("iskra-carry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let src = tmp.join("src");
        std::fs::create_dir_all(&src).unwrap();
        sh(
            &src,
            "git init -q && printf 'a\\n' > mod.txt && printf 'x\\n' > del.txt && \
             printf '\\0\\1\\2' > bin.dat && printf 'ign\\n' > .gitignore && \
             git add -A && git commit -qm init && \
             git worktree add -q ../dst HEAD --detach && \
             printf 'b\\n' >> mod.txt && rm del.txt && printf '\\3' >> bin.dat && \
             mkdir -p new/dir && printf 'u\\n' > new/dir/u.txt && printf 'n\\n' > staged.txt && \
             git add staged.txt && ln -s mod.txt link && printf 'z\\n' > ign",
        );
        let before = git_str(&src, &["status", "--porcelain"]).unwrap();
        let dst = tmp.join("dst");
        let c = carry_changes(&src, &dst).unwrap();
        // mod.txt, del.txt, bin.dat, staged.txt
        assert_eq!(c.tracked, 4);
        // new/dir/u.txt and link; `ign` is ignored
        assert_eq!(c.untracked, 2);
        assert_eq!(
            std::fs::read_to_string(dst.join("mod.txt")).unwrap(),
            "a\nb\n"
        );
        assert!(!dst.join("del.txt").exists());
        assert_eq!(
            std::fs::read(dst.join("bin.dat")).unwrap(),
            b"\0\x01\x02\x03"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join("staged.txt")).unwrap(),
            "n\n"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join("new/dir/u.txt")).unwrap(),
            "u\n"
        );
        assert_eq!(
            std::fs::read_link(dst.join("link")).unwrap(),
            Path::new("mod.txt")
        );
        assert!(!dst.join("ign").exists());
        assert_eq!(git_str(&src, &["status", "--porcelain"]).unwrap(), before);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn carry_conflict_reports_and_keeps_worktree() {
        let tmp = std::env::temp_dir().join(format!("iskra-carry-c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let src = tmp.join("src");
        std::fs::create_dir_all(&src).unwrap();
        sh(
            &src,
            "git init -q && printf 'a\\n' > f && git add f && git commit -qm init && \
             git worktree add -q ../dst HEAD --detach && printf 'b\\n' >> f && \
             printf 'other\\n' > ../dst/f",
        );
        let err = carry_changes(&src, &tmp.join("dst")).unwrap_err();
        assert!(err.contains("could not carry"), "{err}");
        assert!(tmp.join("dst").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn review_prompt_substitution() {
        let p = review_prompt(
            DEFAULT_REVIEW_PROMPT,
            "git diff HEAD",
            Some("claude-code"),
            Some("feat/x"),
        );
        assert!(p.contains("the `claude-code` agent made in this repository on branch `feat/x`."));
        assert!(p.contains("`git diff HEAD`"));
        let q = review_prompt("{source_app}|{branch}|{diff_cmd}", "d", None, None);
        assert_eq!(q, "the previous agent||d");
    }

    #[test]
    fn picks_an_installed_agent_other_than_the_author() {
        let (cfg, _) = Config::parse_toml(
            r#"
[agents.adapters.claude-code]
bin = "/nonexistent/claude"

[agents.adapters.codex]
bin = "/nonexistent/codex"

[agents.adapters.zz]
bin = "/bin/sh"
review = ["sh", "{prompt}"]
"#,
        )
        .unwrap();
        let has_review: fn(&AgentAdapter) -> bool = |a| a.review.is_some();
        let (app, _) = pick_agent(&cfg, None, None, Some("claude"), has_review, "review")
            .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(app, "zz");
        let (app, _) = pick_agent(&cfg, Some("codex"), Some("zz"), None, has_review, "review")
            .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(
            app, "codex",
            "an explicit choice wins and skips the PATH check"
        );
        let has_fork: fn(&AgentAdapter) -> bool = |a| a.fork.is_some();
        assert!(pick_agent(&cfg, Some("zz"), None, None, has_fork, "fork").is_err());
        assert!(pick_agent(&cfg, None, None, Some("zz"), has_fork, "fork").is_err());
    }

    #[test]
    fn review_scope_and_diff_commands() {
        let tmp = std::env::temp_dir().join(format!("iskra-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let main = tmp.join("main");
        std::fs::create_dir_all(&main).unwrap();
        sh(
            &main,
            "git init -q -b main && git commit -q --allow-empty -m a && \
             git worktree add -q -b feat ../wt && cd ../wt && git commit -q --allow-empty -m b",
        );
        let wt = tmp.join("wt");
        assert!(!is_linked_worktree(&main));
        assert!(is_linked_worktree(&wt));
        let base = git_str(&main, &["rev-parse", "main"]).unwrap();
        assert_eq!(
            diff_command(&wt, ReviewScope::Branch, None).unwrap(),
            format!("git diff {}", &base[..12])
        );
        assert!(diff_command(&wt, ReviewScope::Branch, Some("nope")).is_err());
        assert_eq!(
            diff_command(&wt, ReviewScope::Worktree, None).unwrap(),
            "git diff HEAD"
        );
        // Single-pass review_prompt does not expand `{branch}` injected via `source_app`.
        let p = review_prompt(
            "{source_app}{branch} {diff_cmd}",
            "git diff HEAD",
            Some("evil{branch}"),
            Some("main"),
        );
        assert!(p.contains("`evil{branch}`"), "unexpected expansion: {p}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A shell pane in `repo` (on `main`) of a new session `s` on a real server.
    fn shell_pane_in_repo(server: &iskra_server::testing::TestServer) -> (PathBuf, PaneId) {
        let repo = server.dir().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        // The server reports a pane's directory with symlinks resolved.
        let repo = std::fs::canonicalize(&repo).unwrap();
        sh(
            &repo,
            "git init -q -b main && git commit -q --allow-empty -m a",
        );
        let reply = rpc(
            server.socket(),
            ClientMsg::NewSession {
                name: "s".into(),
                cols: 80,
                rows: 24,
                cwd: Some(repo.to_string_lossy().into_owned()),
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        );
        let Ok(ServerMsg::PaneCreated { pane, .. }) = reply else {
            panic!("expected PaneCreated, got {reply:?}");
        };
        (repo, pane)
    }

    #[test]
    fn an_empty_answer_to_the_branch_prompt_creates_no_worktree() {
        use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};

        let server = iskra_server::testing::TestServer::start();
        let (repo, pane) = shell_pane_in_repo(&server);
        let src = resolve_source_pane(server.socket(), Some(&format!("%{}", pane.0)))
            .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(src.cwd().map(Path::new), Some(repo.as_path()));
        let agent = SourceAgent {
            pane,
            session_name: src.session_name.clone(),
            session_cwd: src.session_cwd.clone(),
            pane_cwd: src.pane_cwd.clone(),
            session: WireAgentSession {
                app: "claude-code".into(),
                id: "abc-1".into(),
                transcript: None,
                cwd: None,
            },
        };

        // A window that answers both prompts with nothing but a space.
        let mut gui = server.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("s".into()),
                viewport: iskra_proto::WireViewport::for_grid(80, 24, 10, 20),
            },
        )
        .unwrap();
        // Attached once the server has answered.
        read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap();
        let window = std::thread::spawn(move || {
            let mut suggested = Vec::new();
            while suggested.len() < 2 {
                let msg = read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap();
                let Some(ServerMsg::UiPromptRequest { id, prompt }) = msg else {
                    assert!(msg.is_some(), "the server closed the window's connection");
                    continue;
                };
                let WireUiPromptKind::Input {
                    initial_value,
                    required: true,
                    ..
                } = prompt
                else {
                    panic!("expected a text prompt that needs an answer, got {prompt:?}");
                };
                suggested.push(initial_value);
                let result = WireUiPromptResult::Submitted {
                    values: vec![" ".into()],
                    indices: Vec::new(),
                };
                write_frame_blocking(&mut gui, &ClientMsg::RespondUiPrompt { id, result }).unwrap();
            }
            suggested
        });

        let new = new_worktree_from_pane(
            server.socket(),
            &src,
            &NewWtOpts {
                branch: None,
                ask: true,
                layout: None,
                session: None,
                prompt: None,
                focus: true,
                agent: Some("cat"),
            },
        );
        let fork = fork_into_worktree(
            server.socket(),
            &agent,
            &ForkWtOpts {
                branch: None,
                ask: true,
                layout: None,
                session: None,
                carry: true,
                prompt: None,
                focus: true,
            },
        );
        for err in [new.err(), fork.err()] {
            let err = err.expect("an empty branch name to be refused");
            assert_eq!(err.code, 1);
            assert!(
                err.message.contains("branch name is empty"),
                "{}",
                err.message
            );
        }
        assert_eq!(window.join().unwrap(), ["wt/repo-1", "fork/repo-1"]);
        assert_eq!(
            git_str(&repo, &["branch", "--format=%(refname:short)"]).unwrap(),
            "main"
        );
    }

    #[test]
    fn or_new_on_a_pane_without_an_agent_opens_a_fresh_worktree() {
        let server = iskra_server::testing::TestServer::start();
        let (repo, pane) = shell_pane_in_repo(&server);
        let src = resolve_source_pane(server.socket(), Some(&format!("%{}", pane.0)))
            .unwrap_or_else(|e| panic!("{}", e.message));
        assert!(src.has_no_agent());
        // Everything below runs git in the pane's directory. Stop here if that is not the
        // fixture, before a worktree is added to whatever checkout it is instead.
        assert_eq!(src.cwd().map(Path::new), Some(repo.as_path()));

        let opts = NewWtOpts {
            branch: None,
            ask: false,
            layout: None,
            session: None,
            prompt: None,
            focus: true,
            agent: Some("cat"),
        };
        let r = new_worktree_from_pane(server.socket(), &src, &opts)
            .unwrap_or_else(|e| panic!("{}", e.message));

        assert_eq!(r.branch, "wt/repo-1");
        assert_eq!(r.base, git_str(&repo, &["rev-parse", "HEAD"]).unwrap());
        assert_eq!(git_str(&r.path, &["rev-parse", "HEAD"]).unwrap(), r.base);
        assert_eq!(
            git_str(&r.path, &["symbolic-ref", "--short", "HEAD"]).unwrap(),
            "wt/repo-1"
        );
        // `wt merge` / `wt finish` merge it back into the branch it came from.
        assert_eq!(
            git_str(&repo, &["config", "branch.wt/repo-1.iskra-base"]).unwrap(),
            "main"
        );
        // Nothing carried, so no carried-state ref for `wt merge` to compare against.
        assert!(
            git_str(
                &repo,
                &["rev-parse", "--verify", "-q", &carried_ref(&r.branch)]
            )
            .is_err()
        );

        // A tab named after the worktree, in the source pane's session, holding the agent pane.
        let ov = get_overview(server.socket()).unwrap();
        let s = ov.iter().find(|s| s.name == "s").expect("session s");
        let tab = s
            .tabs
            .iter()
            .find(|t| t.name == r.handle)
            .unwrap_or_else(|| panic!("no tab `{}` in {:?}", r.handle, s.tabs));
        assert!(tab.panes.iter().any(|p| p.id.0 == r.pane));

        // The next default name doesn't collide.
        let r2 = new_worktree_from_pane(server.socket(), &src, &opts)
            .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(r2.branch, "wt/repo-2");
    }

    #[test]
    fn only_new_starts_over_from_an_agent_pane_with_no_session_record() {
        let server = iskra_server::testing::TestServer::start();
        let (repo, pane) = shell_pane_in_repo(&server);
        let reply = rpc(
            server.socket(),
            ClientMsg::SetAgentStatus {
                pane,
                id: None,
                state: Some(iskra_proto::WireAgentState::Working),
                kind: None,
                progress: None,
                app: Some("claude-code".into()),
                title: None,
                message: String::new(),
            },
        );
        assert!(matches!(reply, Ok(ServerMsg::Ok)), "{reply:?}");

        // Forking would lose the conversation, and starting a fresh agent instead would hide that.
        let args: Vec<String> = [&format!("%{}", pane.0), "--wt", "--or-new"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let Err(err) = run_fork(server.socket(), &args) else {
            panic!("fork --or-new on an agent pane must be refused");
        };
        assert_eq!(err.code, EXIT_NO_SESSION, "{}", err.message);
        assert!(err.message.contains("no agent session"), "{}", err.message);
        assert!(!repo.with_file_name("repo__worktrees").exists());

        // `--new` asks for exactly that, so the agent here doesn't matter. The unknown layout
        // stops it after the worktree is made, before the default agent would really start.
        let args: Vec<String> = [&format!("%{}", pane.0), "--wt", "--new", "--layout", "nope"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let Err(err) = run_fork(server.socket(), &args) else {
            panic!("the layout `nope` must be unknown");
        };
        assert!(err.message.contains("unknown layout"), "{}", err.message);
        assert_eq!(
            git_str(&repo, &["config", "branch.wt/repo-1.iskra-base"]).unwrap(),
            "main"
        );
    }
}
